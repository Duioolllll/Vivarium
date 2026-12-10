//! Build + docker reservation persistence.

use std::collections::BTreeMap;
use std::path::PathBuf;

use anyhow::Result;
use rusqlite::params;
use serde::{Deserialize, Serialize};
use vivarium_core::gate::{BuildCgroup, GateKey};
use vivarium_core::{AgentId, Event};

use crate::docker::Reservation;

use super::{Sample, Store};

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

impl Store {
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

}
