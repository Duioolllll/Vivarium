//! History samples, estimates inputs, finished-sample retry.

use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use vivarium_core::history::{BinaryIdentity, BoundSample, SampleOutcome};

use super::Store;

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

impl Store {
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

    pub(super) fn drain_finished_sample(db: &Connection, launch: i64) -> Result<()> {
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

    pub(super) fn insert_sample(db: &Connection, signature: &str, sample: &Sample) -> Result<()> {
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
}
