use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};

use anyhow::Result;
use rusqlite::{params, Connection, OptionalExtension, Transaction};
use serde::{Deserialize, Serialize};
use vivarium_core::admission::Reason;
use vivarium_core::config::{AgentConfig, CapacityLostPolicy, ResourceSources};
use vivarium_core::gate::{BuildCgroup, GateKey};
use vivarium_core::history::{BinaryIdentity, BoundSample, SampleOutcome};
use vivarium_core::runtime_model::{
    reservation_transition, InvalidTransition, Launch, Placement, ReservationEvent,
    ReservationState,
};
use vivarium_core::{
    AgentId, AgentState, Event, MemoryEvents, OwnershipRecord, PlatformError, Priority,
};
use vivarium_providers::{RestartKind, ResumeUnsupported};
use vivarium_sys::worktree::{CheckpointRegistration, RestoreOutcome, RestorePlan, RestoreUpdate};

use crate::docker::Reservation;
use crate::providers::{restart_kind_from_name, restart_kind_name, PendingRestart, WorkFileStatus};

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

/// Retention for `idempotency_keys` rows (ARCHITECTURE §4: 24 hours).
#[allow(dead_code)]
pub(crate) const IDEMPOTENCY_RETENTION_S: i64 = 24 * 60 * 60;
/// Default lease TTL for a reservation that is not claimed in time.
#[allow(dead_code)]
pub(crate) const RESERVATION_TTL_DEFAULT_S: i64 = 60;
/// Maximum lease TTL for a reservation.
#[allow(dead_code)]
pub(crate) const RESERVATION_TTL_MAX_S: i64 = 600;
/// Longest accepted idempotency key (bytes, ARCH section 4).
pub(crate) const MAX_IDEMPOTENCY_KEY_LEN: usize = 128;
/// Accepted lease-token length range (bytes) for exec/spawn replay.
pub(crate) const MIN_LEASE_TOKEN_LEN: usize = 16;
pub(crate) const MAX_LEASE_TOKEN_LEN: usize = 128;

#[allow(dead_code)]
/// One persisted daemon-side reservation (migration 7). Times are epoch
/// seconds supplied by the caller so tests can drive TTL and pruning.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ReservationRecord {
    pub id: String,
    pub generation: i64,
    pub state: ReservationState,
    pub reserved_bytes: u64,
    pub lease_token_hash: Option<String>,
    pub ttl_s: i64,
    pub expires_at: Option<i64>,
    pub idempotency_key: Option<String>,
    pub params_hash: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
    pub diagnostic: Option<String>,
}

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

/// Creation parameters for [`Store::create_reservation`]. `id: None`
/// generates a random id; `ttl_s: None` uses the 60 s default.
#[derive(Debug, Clone, Default)]
#[allow(dead_code)]
pub(crate) struct NewReservation {
    pub id: Option<String>,
    pub reserved_bytes: u64,
    pub ttl_s: Option<i64>,
    pub lease_token_hash: Option<String>,
    pub idempotency_key: Option<String>,
    pub params_hash: Option<String>,
}

/// Typed failures of the reservation store. Bad rows are reported here as
/// diagnostics, never panics.
#[derive(Debug)]
#[allow(dead_code)]
pub(crate) enum ReservationError {
    NotFound(String),
    StaleGeneration {
        id: String,
        expected: i64,
        actual: i64,
    },
    InvalidTransition(InvalidTransition),
    IdempotencyConflict(String),
    LeaseMismatch(String),
    Invalid(String),
    Database(rusqlite::Error),
}

impl std::fmt::Display for ReservationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotFound(id) => write!(f, "reservation not found: {id}"),
            Self::StaleGeneration {
                id,
                expected,
                actual,
            } => write!(
                f,
                "stale generation for reservation {id}: expected {expected}, actual {actual}"
            ),
            Self::InvalidTransition(error) => write!(f, "{error}"),
            Self::IdempotencyConflict(key) => {
                write!(f, "idempotency key reused with different parameters: {key}")
            }
            Self::LeaseMismatch(id) => write!(f, "lease token mismatch for reservation {id}"),
            Self::Invalid(message) => write!(f, "invalid reservation: {message}"),
            Self::Database(error) => write!(f, "reservation store: {error}"),
        }
    }
}

impl std::error::Error for ReservationError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::InvalidTransition(error) => Some(error),
            Self::Database(error) => Some(error),
            _ => None,
        }
    }
}

impl From<rusqlite::Error> for ReservationError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Database(error)
    }
}

impl From<serde_json::Error> for ReservationError {
    fn from(error: serde_json::Error) -> Self {
        Self::Invalid(error.to_string())
    }
}

/// Parse a persisted snake_case state. Unknown values are a diagnostic,
/// not a panic (the frozen enum has `as_str` but no inverse).
fn reservation_state_from_name(name: &str) -> Result<ReservationState, ReservationError> {
    ReservationState::ALL
        .iter()
        .find(|state| state.as_str() == name)
        .copied()
        .ok_or_else(|| ReservationError::Invalid(format!("unknown reservation state: {name}")))
}

/// Deterministic internal fingerprint of reservation parameters, used
/// only to detect idempotency-key reuse with different parameters
/// (FNV-1a; not a security hash). Lease tokens arrive already hashed.
#[allow(dead_code)]
pub(crate) fn reservation_params_hash(reserved_bytes: u64, ttl_s: i64) -> String {
    let hash = vivarium_core::history::fnv1a64(format!("{reserved_bytes}:{ttl_s}").as_bytes());
    format!("{hash:016x}")
}

fn resolve_ttl(ttl_s: Option<i64>) -> i64 {
    match ttl_s {
        Some(value) if value > 0 => value.min(RESERVATION_TTL_MAX_S),
        _ => RESERVATION_TTL_DEFAULT_S,
    }
}

fn random_reservation_id() -> Result<String, ReservationError> {
    let bytes = vivarium_sys::random_bytes(16).map_err(|error| {
        ReservationError::Invalid(format!("cannot generate a reservation id: {error}"))
    })?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

/// SHA-256 hex digest (compact FIPS 180-4 implementation used only
/// for lease-token hashing; no new dependency).
pub(crate) fn sha256_hex(data: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut state: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut padded = data.to_vec();
    padded.push(0x80);
    while padded.len() % 64 != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());
    for block in padded.chunks_exact(64) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes(block[i * 4..i * 4 + 4].try_into().unwrap());
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let (mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h) = (
            state[0], state[1], state[2], state[3], state[4], state[5], state[6], state[7],
        );
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ (!e & g);
            let t1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        for (slot, value) in state.iter_mut().zip([a, b, c, d, e, f, g, h]) {
            *slot = slot.wrapping_add(value);
        }
    }
    state.iter().map(|word| format!("{word:08x}")).collect()
}

/// Hash a lease token for storage/comparison (M-9): the DB holds
/// only this digest, never the plaintext token.
pub(crate) fn hash_lease_token(token: &str) -> String {
    sha256_hex(token.as_bytes())
}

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

    /// Persist the v0.2 Terminal ownership fields for a new launch in the
    /// same transaction as the launch. Boot id / cgroup inode are filled
    /// in separately by the caller that knows them (see
    /// `fill_ownership_identity`); they are never cleared here.
    fn upsert_terminal_ownership(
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
        rows.map(|row| {
            let mut agent: Agent = serde_json::from_str(&row?)?;
            // Legacy rows predate the typed flag: derive it once at
            // the persistence boundary (F-18), never re-parse later.
            agent.capacity_reason = reason_is_capacity(agent.reason.as_deref());
            Ok(agent)
        })
        .collect()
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

type ReservationRow = (
    String,
    i64,
    String,
    i64,
    Option<String>,
    i64,
    Option<i64>,
    Option<String>,
    Option<String>,
    i64,
    i64,
    Option<String>,
);

impl Store {
    fn reservation_from_row(row: ReservationRow) -> Result<ReservationRecord, ReservationError> {
        let (
            id,
            generation,
            state,
            reserved_bytes,
            lease_token_hash,
            ttl_s,
            expires_at,
            idempotency_key,
            params_hash,
            created_at,
            updated_at,
            diagnostic,
        ) = row;
        let state = reservation_state_from_name(&state)?;
        let reserved_bytes = u64::try_from(reserved_bytes).map_err(|_| {
            ReservationError::Invalid(format!(
                "negative reserved_bytes for reservation {id}: {reserved_bytes}"
            ))
        })?;
        Ok(ReservationRecord {
            id,
            generation,
            state,
            reserved_bytes,
            lease_token_hash,
            ttl_s,
            expires_at,
            idempotency_key,
            params_hash,
            created_at,
            updated_at,
            diagnostic,
        })
    }

    #[allow(dead_code)]
    fn reservation_row(
        db: &Connection,
        id: &str,
    ) -> Result<Option<ReservationRecord>, ReservationError> {
        let row = db
            .query_row(
                "SELECT id, generation, state, reserved_bytes, lease_token_hash, ttl_s,
                        expires_at, idempotency_key, params_hash, created_at, updated_at,
                        diagnostic
                 FROM reservations WHERE id = ?1",
                [id],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                        row.get(6)?,
                        row.get(7)?,
                        row.get(8)?,
                        row.get(9)?,
                        row.get(10)?,
                        row.get(11)?,
                    ))
                },
            )
            .optional()?;
        row.map(Self::reservation_from_row).transpose()
    }

    /// One reservation by id, or `None`. Unknown states and negative byte
    /// counts in stored rows are diagnostics (`ReservationError::Invalid`),
    /// never panics.
    #[allow(dead_code)]
    pub fn reservation(&self, id: &str) -> Result<Option<ReservationRecord>, ReservationError> {
        Self::reservation_row(&self.0, id)
    }

    #[allow(dead_code)]
    pub fn reservations(&self) -> Result<Vec<ReservationRecord>, ReservationError> {
        let mut statement = self.0.prepare(
            "SELECT id, generation, state, reserved_bytes, lease_token_hash, ttl_s,
                    expires_at, idempotency_key, params_hash, created_at, updated_at, diagnostic
             FROM reservations ORDER BY created_at, id",
        )?;
        let rows = statement.query_map([], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
                row.get(6)?,
                row.get(7)?,
                row.get(8)?,
                row.get(9)?,
                row.get(10)?,
                row.get(11)?,
            ))
        })?;
        let mut records = Vec::new();
        for row in rows {
            records.push(Self::reservation_from_row(row?)?);
        }
        Ok(records)
    }

    #[allow(dead_code)]
    pub fn reservations_in_states(
        &self,
        states: &[ReservationState],
    ) -> Result<Vec<ReservationRecord>, ReservationError> {
        Ok(self
            .reservations()?
            .into_iter()
            .filter(|record| states.contains(&record.state))
            .collect())
    }

    /// Create a reservation and queue it (Requested to Queued at
    /// generation one) in one transaction. With an idempotency key, a
    /// replay with the same parameters returns the stored response and
    /// different parameters are an `IdempotencyConflict`.
    #[allow(dead_code)]
    pub fn create_reservation(
        &mut self,
        new: NewReservation,
        now: i64,
    ) -> Result<ReservationRecord, ReservationError> {
        let ttl_s = resolve_ttl(new.ttl_s);
        let params_hash = new
            .params_hash
            .clone()
            .unwrap_or_else(|| reservation_params_hash(new.reserved_bytes, ttl_s));
        if new.reserved_bytes > i64::MAX as u64 {
            return Err(ReservationError::Invalid(format!(
                "reserved_bytes {} exceeds the SQLite integer range",
                new.reserved_bytes
            )));
        }
        let id = match new.id {
            Some(id) if !id.is_empty() => id,
            _ => random_reservation_id()?,
        };
        let tx = self
            .0
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        tx.execute(
            "DELETE FROM idempotency_keys WHERE created_at < ?1",
            [now.saturating_sub(IDEMPOTENCY_RETENTION_S)],
        )?;
        if let Some(key) = &new.idempotency_key {
            let existing = tx
                .query_row(
                    "SELECT params_hash, response_json FROM idempotency_keys WHERE key = ?1",
                    [key],
                    |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
                )
                .optional()?;
            if let Some((stored_hash, response_json)) = existing {
                if stored_hash != params_hash {
                    return Err(ReservationError::IdempotencyConflict(key.clone()));
                }
                return Ok(serde_json::from_str(&response_json)?);
            }
        }
        let record = ReservationRecord {
            id: id.clone(),
            generation: 1,
            state: ReservationState::Queued,
            reserved_bytes: new.reserved_bytes,
            lease_token_hash: new.lease_token_hash.as_ref().map(|t| hash_lease_token(t)),
            ttl_s,
            expires_at: None,
            idempotency_key: new.idempotency_key.clone(),
            params_hash: Some(params_hash.clone()),
            created_at: now,
            updated_at: now,
            diagnostic: None,
        };
        tx.execute(
            "INSERT INTO reservations (id, generation, state, reserved_bytes, lease_token_hash,
                 ttl_s, expires_at, idempotency_key, params_hash, created_at, updated_at, diagnostic)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
            params![
                record.id,
                record.generation,
                record.state.as_str(),
                i64::try_from(record.reserved_bytes).map_err(|_| {
                    ReservationError::Invalid("reserved_bytes out of range".into())
                })?,
                record.lease_token_hash,
                record.ttl_s,
                record.expires_at,
                record.idempotency_key,
                record.params_hash,
                record.created_at,
                record.updated_at,
                record.diagnostic,
            ],
        )?;
        if let Some(key) = &new.idempotency_key {
            tx.execute(
                "INSERT INTO idempotency_keys (key, params_hash, response_json, created_at)
                 VALUES (?1, ?2, ?3, ?4)",
                params![key, params_hash, serde_json::to_string(&record)?, now],
            )?;
        }
        tx.commit()?;
        Ok(record)
    }

    /// Apply one frozen state-machine event, persisted atomically:
    /// one transaction, generation bumped by one, `expected_generation`
    /// (when given) must match or the transition is discarded as stale.
    /// Entering Reserved stamps the lease expiry; terminal states clear
    /// it; CapacityRestored clears the diagnostic.
    #[allow(dead_code)]
    pub fn transition_reservation(
        &mut self,
        id: &str,
        event: ReservationEvent,
        expected_generation: Option<i64>,
        now: i64,
        diagnostic: Option<String>,
    ) -> Result<ReservationRecord, ReservationError> {
        let tx = self
            .0
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let current = Self::reservation_row(&tx, id)?
            .ok_or_else(|| ReservationError::NotFound(id.to_string()))?;
        if let Some(expected) = expected_generation {
            if expected != current.generation {
                return Err(ReservationError::StaleGeneration {
                    id: id.to_string(),
                    expected,
                    actual: current.generation,
                });
            }
        }
        let next = reservation_transition(current.state, event)
            .map_err(ReservationError::InvalidTransition)?;
        let expires_at = match next {
            ReservationState::Reserved => Some(now.saturating_add(current.ttl_s)),
            ReservationState::Released
            | ReservationState::Failed
            | ReservationState::Expired
            | ReservationState::Rejected => None,
            _ => current.expires_at,
        };
        let diagnostic_value: Option<Option<String>> =
            if event == ReservationEvent::CapacityRestored {
                Some(None)
            } else {
                diagnostic.clone().map(Some)
            };
        let changed = tx.execute(
            "UPDATE reservations
             SET state = ?3, generation = generation + 1, updated_at = ?4,
                 expires_at = ?5,
                 diagnostic = CASE WHEN ?6 = 1 THEN NULL
                                   WHEN ?7 IS NOT NULL THEN ?7
                                   ELSE diagnostic END
             WHERE id = ?1 AND generation = ?2",
            params![
                id,
                current.generation,
                next.as_str(),
                now,
                expires_at,
                i64::from(matches!(diagnostic_value, Some(None))),
                diagnostic_value.flatten(),
            ],
        )?;
        if changed != 1 {
            return Err(ReservationError::StaleGeneration {
                id: id.to_string(),
                expected: current.generation,
                actual: current.generation.saturating_add(1),
            });
        }
        tx.commit()?;
        self.reservation(id)?
            .ok_or_else(|| ReservationError::NotFound(id.to_string()))
    }

    #[allow(dead_code)]
    fn transition(
        &mut self,
        id: &str,
        event: ReservationEvent,
        expected_generation: Option<i64>,
        now: i64,
    ) -> Result<ReservationRecord, ReservationError> {
        self.transition_reservation(id, event, expected_generation, now, None)
    }

    /// Queued -> Reserved (admission fits). Stamps the lease TTL expiry.
    #[allow(dead_code)]
    pub fn fit_reservation(
        &mut self,
        id: &str,
        expected_generation: Option<i64>,
        now: i64,
    ) -> Result<ReservationRecord, ReservationError> {
        self.transition(id, ReservationEvent::Admit, expected_generation, now)
    }

    /// Reserved -> Starting. The lease token hash, when one was stored at
    /// creation, must match. No second reservation is created (A-4).
    #[allow(dead_code)]
    pub fn claim_reservation(
        &mut self,
        id: &str,
        lease_token_hash: Option<&str>,
        expected_generation: Option<i64>,
        now: i64,
    ) -> Result<ReservationRecord, ReservationError> {
        let current = self
            .reservation(id)?
            .ok_or_else(|| ReservationError::NotFound(id.to_string()))?;
        if let Some(stored) = &current.lease_token_hash {
            let presented = lease_token_hash.map(hash_lease_token);
            if presented.as_deref() != Some(stored.as_str()) {
                return Err(ReservationError::LeaseMismatch(id.to_string()));
            }
        }
        self.transition(id, ReservationEvent::Claim, expected_generation, now)
    }

    /// Starting -> Active (launch succeeded and GO was given).
    #[allow(dead_code)]
    pub fn activate_reservation(
        &mut self,
        id: &str,
        expected_generation: Option<i64>,
        now: i64,
    ) -> Result<ReservationRecord, ReservationError> {
        self.transition(id, ReservationEvent::LaunchGo, expected_generation, now)
    }

    /// Starting -> Failed (launch failed before GO).
    #[allow(dead_code)]
    pub fn fail_reservation(
        &mut self,
        id: &str,
        expected_generation: Option<i64>,
        now: i64,
        diagnostic: Option<String>,
    ) -> Result<ReservationRecord, ReservationError> {
        self.transition_reservation(
            id,
            ReservationEvent::LaunchFailed,
            expected_generation,
            now,
            diagnostic,
        )
    }

    /// Caller cancellation (-> Released from Requested/Queued/Reserved/
    /// CapacityLost, per the frozen machine).
    #[allow(dead_code)]
    pub fn cancel_reservation(
        &mut self,
        id: &str,
        expected_generation: Option<i64>,
        now: i64,
    ) -> Result<ReservationRecord, ReservationError> {
        self.transition(id, ReservationEvent::Cancel, expected_generation, now)
    }

    /// Release a reservation. Active/Starting/Stopping follow the frozen
    /// machine (Exit/Stop); a second release of an already terminal
    /// reservation is a no-op that only persists a `duplicate_release`
    /// diagnostic (generation unchanged), so duplicate completions are
    /// discarded instead of corrupting state.
    #[allow(dead_code)]
    pub fn release_reservation(
        &mut self,
        id: &str,
        expected_generation: Option<i64>,
        now: i64,
    ) -> Result<ReservationRecord, ReservationError> {
        let current = self
            .reservation(id)?
            .ok_or_else(|| ReservationError::NotFound(id.to_string()))?;
        if let Some(expected) = expected_generation {
            if expected != current.generation {
                return Err(ReservationError::StaleGeneration {
                    id: id.to_string(),
                    expected,
                    actual: current.generation,
                });
            }
        }
        if current.state.is_terminal() {
            if current.diagnostic.as_deref() == Some("duplicate_release") {
                return Ok(current);
            }
            let tx = self
                .0
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            let changed = tx.execute(
                "UPDATE reservations SET diagnostic = 'duplicate_release', updated_at = ?3
                 WHERE id = ?1 AND generation = ?2",
                params![id, current.generation, now],
            )?;
            if changed != 1 {
                return Err(ReservationError::StaleGeneration {
                    id: id.to_string(),
                    expected: current.generation,
                    actual: current.generation.saturating_add(1),
                });
            }
            tx.commit()?;
            return self
                .reservation(id)?
                .ok_or_else(|| ReservationError::NotFound(id.to_string()));
        }
        let event = match current.state {
            ReservationState::Active | ReservationState::Stopping => ReservationEvent::Exit,
            ReservationState::Starting => ReservationEvent::Stop,
            ReservationState::Requested
            | ReservationState::Queued
            | ReservationState::Reserved
            | ReservationState::CapacityLost => ReservationEvent::Cancel,
            ReservationState::Evicted => {
                return Err(ReservationError::InvalidTransition(InvalidTransition {
                    from: ReservationState::Evicted,
                    event: ReservationEvent::Cancel,
                }))
            }
            ReservationState::Released
            | ReservationState::Failed
            | ReservationState::Expired
            | ReservationState::Rejected => unreachable!("terminal handled above"),
        };
        self.transition_reservation(id, event, expected_generation, now, Some("released".into()))
    }

    /// Expire one reservation whose lease TTL has elapsed. Only Reserved
    /// can expire; Active is never TTL-expired (ARCHITECTURE §4).
    #[allow(dead_code)]
    pub fn expire_reservation(
        &mut self,
        id: &str,
        expected_generation: Option<i64>,
        now: i64,
    ) -> Result<ReservationRecord, ReservationError> {
        let current = self
            .reservation(id)?
            .ok_or_else(|| ReservationError::NotFound(id.to_string()))?;
        if current.state != ReservationState::Reserved {
            return Err(ReservationError::InvalidTransition(InvalidTransition {
                from: current.state,
                event: ReservationEvent::LeaseExpired,
            }));
        }
        match current.expires_at {
            Some(expires_at) if expires_at <= now => {}
            _ => {
                return Err(ReservationError::Invalid(format!(
                    "reservation {id} lease has not expired at {now}"
                )))
            }
        }
        self.transition_reservation(
            id,
            ReservationEvent::LeaseExpired,
            expected_generation,
            now,
            Some("ttl_expired".into()),
        )
    }

    /// Expire every Reserved reservation past its lease expiry.
    #[allow(dead_code)]
    pub fn expire_reservations(
        &mut self,
        now: i64,
    ) -> Result<Vec<ReservationRecord>, ReservationError> {
        let mut statement = self.0.prepare(
            "SELECT id, generation FROM reservations
             WHERE state = 'reserved' AND expires_at IS NOT NULL AND expires_at <= ?1
             ORDER BY expires_at, id",
        )?;
        let rows = statement.query_map([now], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })?;
        let mut candidates = Vec::new();
        for row in rows {
            candidates.push(row?);
        }
        drop(statement);
        let mut expired = Vec::new();
        for (id, generation) in candidates {
            if let Ok(record) = self.expire_reservation(&id, Some(generation), now) {
                expired.push(record);
            }
        }
        Ok(expired)
    }

    /// Queued -> CapacityLost (A-10) with a diagnostic.
    #[allow(dead_code)]
    pub fn mark_capacity_lost(
        &mut self,
        id: &str,
        expected_generation: Option<i64>,
        now: i64,
        diagnostic: String,
    ) -> Result<ReservationRecord, ReservationError> {
        self.transition_reservation(
            id,
            ReservationEvent::CapacityLost,
            expected_generation,
            now,
            Some(diagnostic),
        )
    }

    /// CapacityLost -> Queued (capacity fits again); clears the diagnostic.
    #[allow(dead_code)]
    pub fn restore_capacity(
        &mut self,
        id: &str,
        expected_generation: Option<i64>,
        now: i64,
    ) -> Result<ReservationRecord, ReservationError> {
        self.transition(
            id,
            ReservationEvent::CapacityRestored,
            expected_generation,
            now,
        )
    }

    /// Requested/CapacityLost -> Rejected (A-10 reject policy).
    #[allow(dead_code)]
    pub fn reject_reservation(
        &mut self,
        id: &str,
        expected_generation: Option<i64>,
        now: i64,
        diagnostic: Option<String>,
    ) -> Result<ReservationRecord, ReservationError> {
        self.transition_reservation(
            id,
            ReservationEvent::Reject,
            expected_generation,
            now,
            diagnostic,
        )
    }

    /// Apply the A-10 policy for one waiting reservation against the
    /// tightest domain budget `T_eff - H`: `lost` when
    /// `reserved_bytes > tightest_budget_bytes`. Wait marks/restores;
    /// reject first marks CapacityLost, then Rejected (the frozen machine
    /// has no Queued -> Rejected edge). Returns the resulting record, or
    /// `None` when no transition was needed.
    #[allow(dead_code)]
    pub fn apply_capacity_policy(
        &mut self,
        record: &ReservationRecord,
        tightest_budget_bytes: i128,
        policy: CapacityLostPolicy,
        now: i64,
        diagnostic: String,
    ) -> Result<Option<ReservationRecord>, ReservationError> {
        let lost = i128::from(record.reserved_bytes) > tightest_budget_bytes;
        match (record.state, lost, policy) {
            (ReservationState::Queued, true, CapacityLostPolicy::Wait) => {
                Ok(Some(self.mark_capacity_lost(
                    record.id.as_str(),
                    Some(record.generation),
                    now,
                    diagnostic,
                )?))
            }
            (ReservationState::Queued, true, CapacityLostPolicy::Reject) => {
                let marked = self.mark_capacity_lost(
                    record.id.as_str(),
                    Some(record.generation),
                    now,
                    diagnostic.clone(),
                )?;
                Ok(Some(self.reject_reservation(
                    record.id.as_str(),
                    Some(marked.generation),
                    now,
                    Some(diagnostic),
                )?))
            }
            (ReservationState::CapacityLost, true, CapacityLostPolicy::Reject) => {
                Ok(Some(self.reject_reservation(
                    record.id.as_str(),
                    Some(record.generation),
                    now,
                    Some(diagnostic),
                )?))
            }
            (ReservationState::CapacityLost, false, _) => Ok(Some(self.restore_capacity(
                record.id.as_str(),
                Some(record.generation),
                now,
            )?)),
            _ => Ok(None),
        }
    }

    /// Stop requested (Starting -> Stopping, Active -> Released).
    #[allow(dead_code)]
    pub fn stop_reservation(
        &mut self,
        id: &str,
        expected_generation: Option<i64>,
        now: i64,
    ) -> Result<ReservationRecord, ReservationError> {
        self.transition(id, ReservationEvent::Stop, expected_generation, now)
    }

    /// Active -> Evicted under pressure.
    #[allow(dead_code)]
    pub fn evict_reservation(
        &mut self,
        id: &str,
        expected_generation: Option<i64>,
        now: i64,
    ) -> Result<ReservationRecord, ReservationError> {
        self.transition(id, ReservationEvent::Evict, expected_generation, now)
    }

    /// Evicted -> Queued for re-admission.
    #[allow(dead_code)]
    pub fn requeue_reservation(
        &mut self,
        id: &str,
        expected_generation: Option<i64>,
        now: i64,
    ) -> Result<ReservationRecord, ReservationError> {
        self.transition(id, ReservationEvent::Requeue, expected_generation, now)
    }

    /// Requested -> Queued (creation already lands in Queued; exposed for
    /// completeness of the frozen machine).
    #[allow(dead_code)]
    pub fn queue_reservation(
        &mut self,
        id: &str,
        expected_generation: Option<i64>,
        now: i64,
    ) -> Result<ReservationRecord, ReservationError> {
        self.transition(id, ReservationEvent::Queue, expected_generation, now)
    }

    /// Stored idempotency response for `key`, if any.
    #[allow(dead_code)]
    pub fn idempotency_replay(
        &self,
        key: &str,
    ) -> Result<Option<(String, String)>, ReservationError> {
        Ok(self
            .0
            .query_row(
                "SELECT params_hash, response_json FROM idempotency_keys WHERE key = ?1",
                [key],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?)
    }

    /// Record an idempotency response. Same key + same parameters is a
    /// replay no-op; same key + different parameters conflicts.
    #[allow(dead_code)]
    pub fn idempotency_store(
        &mut self,
        key: &str,
        params_hash: &str,
        response_json: &str,
        now: i64,
    ) -> Result<(), ReservationError> {
        let tx = self
            .0
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let existing = tx
            .query_row(
                "SELECT params_hash FROM idempotency_keys WHERE key = ?1",
                [key],
                |row| row.get::<_, String>(0),
            )
            .optional()?;
        if let Some(stored) = existing {
            if stored != params_hash {
                return Err(ReservationError::IdempotencyConflict(key.to_string()));
            }
            return Ok(());
        }
        tx.execute(
            "INSERT INTO idempotency_keys (key, params_hash, response_json, created_at)
             VALUES (?1, ?2, ?3, ?4)",
            params![key, params_hash, response_json, now],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Prune terminal exec/spawn records past the retention bound
    /// (the same 24 h rule as idempotency keys, E2-R1/B4): a
    /// `spawn_exits` row is deleted only once its reservation is
    /// terminal AND past retention, together with its ownership and
    /// reservation rows. History (the `history` table) keeps the
    /// outcome. Returns the number of reservation rows removed.
    pub fn prune_terminal_exec_data(&self, now: i64) -> Result<usize, ReservationError> {
        let cutoff = now.saturating_sub(IDEMPOTENCY_RETENTION_S);
        let tx = self.0.unchecked_transaction()?;
        tx.execute(
            "DELETE FROM spawn_exits WHERE worker_id IN (
                 SELECT id FROM reservations
                 WHERE state IN ('released', 'failed', 'expired', 'rejected')
                   AND updated_at < ?1)",
            [cutoff],
        )?;
        tx.execute(
            "DELETE FROM agent_ownership WHERE agent IN (
                 SELECT substr(id, 6) FROM reservations
                 WHERE (id LIKE 'exec-%' OR id LIKE 'spawn-%')
                   AND state IN ('released', 'failed', 'expired', 'rejected')
                   AND updated_at < ?1)",
            [cutoff],
        )?;
        let removed = tx.execute(
            "DELETE FROM reservations
             WHERE (id LIKE 'exec-%' OR id LIKE 'spawn-%')
               AND state IN ('released', 'failed', 'expired', 'rejected')
               AND updated_at < ?1",
            [cutoff],
        )?;
        tx.commit()?;
        Ok(removed)
    }

    /// Delete idempotency keys older than the 24 h retention. Returns the
    /// number of rows removed.
    #[allow(dead_code)]
    pub fn prune_idempotency_keys(&self, now: i64) -> Result<usize, ReservationError> {
        Ok(self.0.execute(
            "DELETE FROM idempotency_keys WHERE created_at < ?1",
            [now.saturating_sub(IDEMPOTENCY_RETENTION_S)],
        )?)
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
                assert_eq!(version_after, 11);
                for table in ["provider_session_ids", "agent_restarts"] {
                    let exists: bool = store
                        .0
                        .query_row(
                            "SELECT EXISTS (SELECT 1 FROM sqlite_master
                             WHERE type = 'table' AND name = ?1)",
                            [table],
                            |row| row.get(0),
                        )
                        .unwrap();
                    assert!(exists, "migration 10 table {table}");
                }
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
    fn migration_10_applies_on_migration_8_and_9_shaped_databases() {
        // Migration 9 is reserved for the paused A-6 work; migration 10
        // must land cleanly on a current migration-8 DB and on a DB
        // already stamped 9 with foreign tables present.
        for version in [8_i64, 9_i64] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("db");
            {
                let old = Connection::open(&path).unwrap();
                old.execute_batch(
                    "CREATE TABLE agents (id TEXT PRIMARY KEY, record TEXT NOT NULL);
                     CREATE TABLE agent_ownership (agent TEXT PRIMARY KEY);",
                )
                .unwrap();
                if version == 9 {
                    old.execute_batch("CREATE TABLE a6_reserved_marker (x TEXT);")
                        .unwrap();
                }
                old.pragma_update(None, "user_version", version).unwrap();
            }
            let agent_id = AgentId("w4-agent".into());
            for _ in 0..2 {
                let mut store = Store::open(&path).unwrap();
                let version_after = store
                    .0
                    .pragma_query_value(None, "user_version", |row| row.get::<_, i64>(0))
                    .unwrap();
                assert_eq!(version_after, 11, "from version {version}");

                if store.session_id_for_launch(11).unwrap().is_none() {
                    assert_eq!(store.latest_session_id(&agent_id).unwrap(), None);
                }
                store.record_session_id(11, &agent_id, "sess-1").unwrap();
                store.record_session_id(12, &agent_id, "sess-1").unwrap();
                assert_eq!(
                    store.session_id_for_launch(11).unwrap().as_deref(),
                    Some("sess-1")
                );
                assert_eq!(
                    store.latest_session_id(&agent_id).unwrap().as_deref(),
                    Some("sess-1")
                );
                store
                    .record_restart(
                        12,
                        &agent_id,
                        RestartKind::SessionResume,
                        None,
                        WorkFileStatus::PreservedByCheckpoint,
                        Some("sess-1"),
                    )
                    .unwrap();
                store
                    .record_restart(
                        13,
                        &agent_id,
                        RestartKind::ProcessRerun,
                        Some(&ResumeUnsupported::NotSupported("generic".into())),
                        WorkFileStatus::Unknown,
                        None,
                    )
                    .unwrap();
                let resumed = store.restart_for_launch(12).unwrap().unwrap();
                assert_eq!(resumed.agent, agent_id);
                assert_eq!(resumed.kind, RestartKind::SessionResume);
                assert_eq!(resumed.diagnostic, None);
                assert_eq!(
                    resumed.work_file_status,
                    WorkFileStatus::PreservedByCheckpoint
                );
                assert_eq!(resumed.resumed_session_id.as_deref(), Some("sess-1"));
                let rerun = store.restart_for_launch(13).unwrap().unwrap();
                assert_eq!(rerun.kind, RestartKind::ProcessRerun);
                assert_eq!(
                    rerun.diagnostic,
                    Some(ResumeUnsupported::NotSupported("generic".into()))
                );
                assert_eq!(rerun.work_file_status, WorkFileStatus::Unknown);
                assert_eq!(rerun.resumed_session_id, None);
                assert!(store.restart_for_launch(99).unwrap().is_none());

                // Pending-restart clearing is guarded on Starting.
                let agent: Agent = serde_json::from_value(serde_json::json!({
                    "id": agent_id, "provider": "codex", "repo": "/repo",
                    "state": "Starting", "priority": "interactive",
                    "estimate": 100, "memory_max": 100,
                    "pending_restart": {"work_files": "preserved_by_checkpoint"}
                }))
                .unwrap();
                store.save(&agent, None).unwrap();
                store.clear_pending_restart(&agent_id).unwrap();
                assert_eq!(store.agent(&agent_id).unwrap().pending_restart, None);
                let mut running = store.agent(&agent_id).unwrap();
                running.state = AgentState::Running;
                store.save(&running, None).unwrap();
                assert!(store.clear_pending_restart(&agent_id).is_err());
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
            11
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

    fn reservation_store() -> (tempfile::TempDir, Store) {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::open(&directory.path().join("db")).unwrap();
        (directory, store)
    }

    fn new_reservation(id: &str, bytes: u64) -> NewReservation {
        NewReservation {
            id: Some(id.into()),
            reserved_bytes: bytes,
            ..NewReservation::default()
        }
    }

    #[test]
    fn migration7_preserves_v6_rows_and_reopen_is_idempotent() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("db");
        // Build a v6-shaped database the way Store::open leaves one at
        // version 6, minus the migration-7 tables, with v0.1 rows in it.
        let mut store = Store::open(&path).unwrap();
        let agent: Agent = serde_json::from_value(serde_json::json!({
            "id": "old-agent", "provider": "codex", "repo": "/repo",
            "state": "Done", "priority": "interactive", "estimate": 100, "memory_max": 200
        }))
        .unwrap();
        store.save(&agent, None).unwrap();
        store
            .sample_once(
                "sig",
                &Sample {
                    peak_bytes: 600,
                    cpu_usec: 95,
                    memory_source: UsageSource::Cgroup,
                    cpu_source: UsageSource::Cgroup,
                },
                "sample-1",
            )
            .unwrap();
        store
            .0
            .execute_batch("DROP TABLE reservations; DROP TABLE idempotency_keys;")
            .unwrap();
        store.0.pragma_update(None, "user_version", 6).unwrap();
        drop(store);

        for _ in 0..2 {
            let mut store = Store::open(&path).unwrap();
            let version: u32 = store
                .0
                .pragma_query_value(None, "user_version", |row| row.get(0))
                .unwrap();
            assert_eq!(version, 11);
            // v0.1 rows are intact.
            assert_eq!(
                store.agent(&AgentId("old-agent".into())).unwrap().id.0,
                "old-agent"
            );
            assert_eq!(store.samples("sig").unwrap().len(), 1);
            // New tables exist and start empty.
            assert!(store.reservations().unwrap().is_empty());
            let idem: i64 = store
                .0
                .query_row("SELECT COUNT(*) FROM idempotency_keys", [], |row| {
                    row.get(0)
                })
                .unwrap();
            assert_eq!(idem, 0);
            // And the new tables are usable after migration.
            let created = store
                .create_reservation(new_reservation("after-migration", 10), 100)
                .unwrap();
            assert_eq!(created.state, ReservationState::Queued);
            store.0.execute("DELETE FROM reservations", []).unwrap();
        }
    }

    #[test]
    fn migration8_backfills_terminal_fields_and_reopen_is_idempotent() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("db");
        // Build a v7-shaped database: a v0.1 agent row carrying an
        // ownership record, plus one agent with no ownership at all.
        let mut store = Store::open(&path).unwrap();
        let owned: Agent = serde_json::from_value(serde_json::json!({
            "id": "owned-agent", "provider": "codex", "repo": "/repo",
            "state": "Done", "priority": "interactive", "estimate": 100, "memory_max": 200,
            "ownership": {
                "agent": "owned-agent", "owner_token": "tok-1",
                "tmux_socket": "/sock", "tmux_session": "$1",
                "root_pid": 4242, "root_start_ticks": 98765,
                "cgroup": "system.slice/agent-owned-agent.scope/workload/pane",
                "worktree": "/wt"
            },
            "launch": {"seq": 17, "scoped": true, "start_events": null}
        }))
        .unwrap();
        let plain: Agent = serde_json::from_value(serde_json::json!({
            "id": "plain-agent", "provider": "codex", "repo": "/repo",
            "state": "Done", "priority": "interactive", "estimate": 100, "memory_max": 200
        }))
        .unwrap();
        store.save(&owned, None).unwrap();
        store.save(&plain, None).unwrap();
        store.0.execute("DROP TABLE agent_ownership", []).unwrap();
        store.0.pragma_update(None, "user_version", 7).unwrap();
        drop(store);

        for _ in 0..2 {
            let store = Store::open(&path).unwrap();
            let version: u32 = store
                .0
                .pragma_query_value(None, "user_version", |row| row.get(0))
                .unwrap();
            assert_eq!(version, 11);
            let fields = store
                .ownership_fields(&AgentId("owned-agent".into()))
                .unwrap()
                .expect("migrated ownership row");
            assert_eq!(fields.generation, 17);
            assert_eq!(fields.placement, "standalone");
            assert_eq!(fields.launch, "terminal");
            assert_eq!(fields.leg, "terminal");
            // New identity fields are unknown for migrated rows.
            assert_eq!(fields.owner_nonce, None);
            assert_eq!(fields.boot_id, None);
            assert_eq!(fields.cgroup_inode, None);
            assert_eq!(fields.host_cgroup, None);
            // Identity the v0.1 record already had is carried over.
            assert_eq!(fields.root_pid, Some(4242));
            assert_eq!(fields.root_start_ticks, Some(98765));
            assert_eq!(
                fields.cgroup.as_deref(),
                Some("system.slice/agent-owned-agent.scope/workload/pane")
            );
            // No ownership record -> no v0.2 row.
            assert!(store
                .ownership_fields(&AgentId("plain-agent".into()))
                .unwrap()
                .is_none());
        }
    }

    #[test]
    fn ownership_fields_round_trip_through_register_launch() {
        let directory = tempfile::tempdir().unwrap();
        let mut store = Store::open(&directory.path().join("db")).unwrap();
        let agent: Agent = serde_json::from_value(serde_json::json!({
            "id": "roundtrip", "provider": "test-agent", "repo": directory.path(),
            "state": "Starting", "priority": "interactive", "estimate": 100, "memory_max": 100,
            "worktree": directory.path()
        }))
        .unwrap();
        store.save(&agent, None).unwrap();
        let record = OwnershipRecord {
            agent: AgentId("roundtrip".into()),
            owner_token: "nonce-tok".into(),
            tmux_socket: "/sock".into(),
            tmux_session: "$3".into(),
            root_pid: 777,
            root_start_ticks: 31337,
            cgroup: "system.slice/agent-roundtrip.scope/workload/pane".into(),
            worktree: directory.path().to_path_buf(),
        };
        store
            .register_launch(&record, "target", None, None, true, None)
            .unwrap();
        let seq = store.agent(&record.agent).unwrap().launch.unwrap().seq;
        let fields = store.ownership_fields(&record.agent).unwrap().unwrap();
        assert_eq!(fields.generation, seq);
        assert_eq!(fields.placement, "standalone");
        assert_eq!(fields.launch, "terminal");
        assert_eq!(fields.leg, "terminal");
        assert_eq!(fields.owner_nonce.as_deref(), Some("nonce-tok"));
        assert_eq!(fields.boot_id, None);
        assert_eq!(fields.cgroup_inode, None);

        // The launcher fills in what it knows; unknowns never clear it.
        store
            .fill_ownership_identity(&record.agent, Some("boot-xyz"), Some(123456))
            .unwrap();
        store
            .fill_ownership_identity(&record.agent, None, None)
            .unwrap();
        let fields = store.ownership_fields(&record.agent).unwrap().unwrap();
        assert_eq!(fields.boot_id.as_deref(), Some("boot-xyz"));
        assert_eq!(fields.cgroup_inode, Some(123456));
        assert_eq!(fields.host_cgroup, None);
    }

    #[test]
    fn in_place_ownership_round_trip_and_listing() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::open(&directory.path().join("db")).unwrap();
        let agent = AgentId("a1b2c3".into());
        store
            .record_in_place_ownership(
                &agent,
                3,
                "nonce-hex",
                "boot-1",
                4242,
                99,
                "/user.slice/user-1000.slice/vivarium.slice/agent-a1b2c3.scope",
                "codex",
                "sig-a1b2c3",
            )
            .unwrap();
        let fields = store.ownership_fields(&agent).unwrap().unwrap();
        assert_eq!(fields.generation, 3);
        assert_eq!(fields.placement, "standalone");
        assert_eq!(fields.launch, "in_place_exec");
        assert_eq!(fields.leg, "in_place");
        assert_eq!(fields.owner_nonce.as_deref(), Some("nonce-hex"));
        assert_eq!(fields.boot_id.as_deref(), Some("boot-1"));
        assert_eq!(fields.cgroup_inode, None);
        assert_eq!(fields.root_pid, Some(4242));
        assert_eq!(fields.root_start_ticks, Some(99));
        assert_eq!(
            fields.cgroup.as_deref(),
            Some("/user.slice/user-1000.slice/vivarium.slice/agent-a1b2c3.scope")
        );
        let listed = store.in_place_ownerships().unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].agent, agent);
        // Terminal rows never appear in the InPlace listing.
        store
            .fill_in_place_cgroup(
                &agent,
                "/user.slice/user-1000.slice/vivarium.slice/agent-a1b2c3.scope",
                777,
            )
            .unwrap();
        let fields = store.ownership_fields(&agent).unwrap().unwrap();
        assert_eq!(fields.cgroup_inode, Some(777));
    }

    #[test]
    fn supervised_ownership_and_spawn_exit_round_trip() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::open(&directory.path().join("db")).unwrap();
        let agent = AgentId("b2c3d4".into());
        store
            .record_supervised_ownership(
                &agent,
                5,
                "nonce-sup",
                "boot-9",
                5150,
                1234,
                "/user.slice/user-1000.slice/vvtest-x.slice/agent-b2c3d4.scope",
                Some(31337),
                "codex",
                "sig-b2c3d4",
            )
            .unwrap();
        let fields = store.ownership_fields(&agent).unwrap().unwrap();
        assert_eq!(fields.launch, "daemon_spawn");
        assert_eq!(fields.leg, "supervised");
        assert_eq!(fields.provider.as_deref(), Some("codex"));
        assert_eq!(fields.signature.as_deref(), Some("sig-b2c3d4"));
        assert_eq!(fields.root_pid, Some(5150));
        assert_eq!(fields.root_start_ticks, Some(1234));
        assert_eq!(fields.cgroup_inode, Some(31337));
        let listed = store.supervised_ownerships().unwrap();
        assert_eq!(listed, vec![fields]);
        assert!(store.in_place_ownerships().unwrap().is_empty());

        assert_eq!(store.spawn_exit("spawn-b2c3d4").unwrap(), None);
        store
            .record_spawn_exit("spawn-b2c3d4", Some(7), None, 7 << 8)
            .unwrap();
        // First delivery wins; a duplicate never rewrites history.
        store
            .record_spawn_exit("spawn-b2c3d4", Some(0), None, 0)
            .unwrap();
        assert_eq!(
            store.spawn_exit("spawn-b2c3d4").unwrap(),
            Some((Some(7), None, 7 << 8))
        );
    }

    #[test]
    fn lease_tokens_are_stored_hashed_and_legacy_rows_rehashed() {
        // M-9: only the SHA-256 digest is stored; claim compares
        // digests; legacy plaintext rows are rehashed on open.
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        // FIPS 180-4 vectors beyond one block: empty input, the 448-bit
        // two-block message, and a multi-block input with a length that
        // is not a multiple of the block size.
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
        assert_eq!(
            sha256_hex(&[b'a'; 1000]),
            "41edece42d63e8d9bf515a9ba6932e1c20cbc9f5a5d134645adb5db1b9737ea3"
        );
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("db");
        {
            let mut store = Store::open(&path).unwrap();
            let mut record = new_reservation("hashed", 100);
            record.lease_token_hash = Some("plain-token-123".into());
            let created = store.create_reservation(record, 1000).unwrap();
            assert_eq!(
                created.lease_token_hash.as_deref(),
                Some(hash_lease_token("plain-token-123").as_str())
            );
            assert_ne!(created.lease_token_hash.as_deref(), Some("plain-token-123"));
            let fitted = store
                .fit_reservation("hashed", Some(created.generation), 1001)
                .unwrap();
            assert!(store
                .claim_reservation("hashed", Some("wrong"), Some(fitted.generation), 1002)
                .is_err());
            store
                .claim_reservation(
                    "hashed",
                    Some("plain-token-123"),
                    Some(fitted.generation),
                    1003,
                )
                .unwrap();
        }
        // Legacy plaintext row inserted directly (pre-M-9 shape) is
        // rehashed on reopen and still claims with the plaintext.
        {
            let db = rusqlite::Connection::open(&path).unwrap();
            db.execute(
                "INSERT INTO reservations (id, generation, state, reserved_bytes, lease_token_hash, ttl_s, expires_at, idempotency_key, params_hash, created_at, updated_at, diagnostic)
                 VALUES ('legacy', 1, 'reserved', 100, 'legacy-token', 60, NULL, NULL, 'h', 1000, 1000, NULL)",
                [],
            )
            .unwrap();
        }
        let mut store = Store::open(&path).unwrap();
        let legacy = store.reservation("legacy").unwrap().unwrap();
        assert_eq!(
            legacy.lease_token_hash.as_deref(),
            Some(hash_lease_token("legacy-token").as_str())
        );
        store
            .claim_reservation(
                "legacy",
                Some("legacy-token"),
                Some(legacy.generation),
                2000,
            )
            .unwrap();
    }

    #[test]
    fn terminal_exec_data_pruned_only_past_retention() {
        // E2-R1/B4: spawn_exits + terminal exec/spawn reservation and
        // ownership rows are pruned only once terminal AND past the
        // 24 h retention; fresh terminals and live rows survive.
        let directory = tempfile::tempdir().unwrap();
        let mut store = Store::open(&directory.path().join("db")).unwrap();
        let now = 2_000_000_000i64;
        let old = now - IDEMPOTENCY_RETENTION_S - 10;
        let make_terminal =
            |store: &mut Store, id: &str, agent: &str, updated: i64, spawn: bool| {
                let mut record = new_reservation(id, 100);
                record.reserved_bytes = 100;
                store.create_reservation(record, updated).unwrap();
                store
                    .0
                    .execute(
                        "UPDATE reservations SET state = 'released', updated_at = ?2 WHERE id = ?1",
                        params![id, updated],
                    )
                    .unwrap();
                if spawn {
                    store
                        .record_supervised_ownership(
                            &AgentId(agent.into()),
                            1,
                            "nonce",
                            "boot",
                            42,
                            7,
                            "/user.slice/x.scope",
                            None,
                            "codex",
                            "sig",
                        )
                        .unwrap();
                    store.record_spawn_exit(id, Some(3), None, 3 << 8).unwrap();
                } else {
                    store
                        .record_in_place_ownership(
                            &AgentId(agent.into()),
                            1,
                            "nonce",
                            "boot",
                            42,
                            7,
                            "/user.slice/x.scope",
                            "codex",
                            "sig",
                        )
                        .unwrap();
                }
            };
        make_terminal(&mut store, "exec-old1", "old1", old, false);
        make_terminal(&mut store, "spawn-old2", "old2", old, true);
        make_terminal(&mut store, "exec-fresh", "fresh", now, false);
        // Live (non-terminal) old reservation must survive.
        let mut live = new_reservation("exec-live", 100);
        live.reserved_bytes = 100;
        store.create_reservation(live, old).unwrap();

        let removed = store.prune_terminal_exec_data(now).unwrap();
        assert_eq!(removed, 2, "old terminal exec+spawn reservations pruned");
        assert!(store.reservation("exec-old1").unwrap().is_none());
        assert!(store.reservation("spawn-old2").unwrap().is_none());
        assert!(
            store.spawn_exit("spawn-old2").unwrap().is_none(),
            "spawn exit pruned with its reservation"
        );
        assert!(
            store.reservation("exec-fresh").unwrap().is_some(),
            "fresh terminal kept"
        );
        assert!(
            store.reservation("exec-live").unwrap().is_some(),
            "live kept"
        );
        assert!(store
            .ownership_fields(&AgentId("old1".into()))
            .unwrap()
            .is_none());
        assert!(store
            .ownership_fields(&AgentId("fresh".into()))
            .unwrap()
            .is_some());
        // Idempotent: a second prune removes nothing more.
        assert_eq!(store.prune_terminal_exec_data(now).unwrap(), 0);
    }

    #[test]
    fn reservation_params_hash_matches_known_fnv_vector() {
        // DB-persisted values must not change when the loop moved
        // to vivarium_core::history::fnv1a64 (FNV-1a 64 of "1000:60").
        assert_eq!(reservation_params_hash(1000, 60), "025a62208d22597c");
    }

    #[test]
    fn create_lands_queued_with_clamped_ttl_and_random_ids() {
        let (_directory, mut store) = reservation_store();
        let record = store
            .create_reservation(new_reservation("r1", 100), 1000)
            .unwrap();
        assert_eq!(record.state, ReservationState::Queued);
        assert_eq!(record.generation, 1);
        assert_eq!(record.ttl_s, 60);
        assert_eq!(record.expires_at, None);
        assert_eq!(record.created_at, 1000);

        let clamped = store
            .create_reservation(
                NewReservation {
                    ttl_s: Some(99_999),
                    ..new_reservation("r2", 100)
                },
                1000,
            )
            .unwrap();
        assert_eq!(clamped.ttl_s, RESERVATION_TTL_MAX_S);

        let random = store
            .create_reservation(
                NewReservation {
                    reserved_bytes: 5,
                    ..NewReservation::default()
                },
                1000,
            )
            .unwrap();
        assert_eq!(random.id.len(), 32);
        assert_ne!(random.id, "r1");
        let reread = store.reservation(&random.id).unwrap().unwrap();
        assert_eq!(reread, random);
    }

    #[test]
    fn every_frozen_transition_is_persisted_or_refused_by_the_store() {
        let (_directory, mut store) = reservation_store();
        for from in ReservationState::ALL {
            for event in ReservationEvent::ALL {
                let id = format!("seed-{from:?}-{event:?}");
                store
                    .0
                    .execute(
                        "INSERT INTO reservations (id, generation, state, reserved_bytes,
                             lease_token_hash, ttl_s, expires_at, idempotency_key, params_hash,
                             created_at, updated_at, diagnostic)
                         VALUES (?1, 5, ?2, 100, NULL, 60, NULL, NULL, NULL, 10, 10, NULL)",
                        params![id, from.as_str()],
                    )
                    .unwrap();
                let expected = reservation_transition(from, event);
                let result = store.transition_reservation(&id, event, Some(5), 20, None);
                let persisted = store.reservation(&id).unwrap().unwrap();
                match expected {
                    Ok(next) => {
                        let record = result.unwrap();
                        assert_eq!(record.state, next, "{from:?} --{event:?}");
                        assert_eq!(persisted.state, next, "{from:?} --{event:?}");
                        assert_eq!(persisted.generation, 6, "{from:?} --{event:?}");
                        assert_eq!(persisted.updated_at, 20);
                        if next == ReservationState::Reserved {
                            assert_eq!(persisted.expires_at, Some(20 + 60));
                        }
                    }
                    Err(_) => {
                        assert!(
                            matches!(
                                result,
                                Err(ReservationError::InvalidTransition(error))
                                    if error.from == from && error.event == event
                            ),
                            "{from:?} --{event:?}: {result:?}"
                        );
                        assert_eq!(persisted.state, from, "{from:?} --{event:?}");
                        assert_eq!(persisted.generation, 5, "{from:?} --{event:?}");
                    }
                }
                store
                    .0
                    .execute("DELETE FROM reservations WHERE id = ?1", [&id])
                    .unwrap();
            }
        }
    }

    #[test]
    fn lifecycle_lease_claim_activate_and_duplicate_completion() {
        let (_directory, mut store) = reservation_store();
        let created = store
            .create_reservation(
                NewReservation {
                    lease_token_hash: Some("lease-hash".into()),
                    ..new_reservation("life", 500)
                },
                100,
            )
            .unwrap();
        let reserved = store
            .fit_reservation("life", Some(created.generation), 110)
            .unwrap();
        assert_eq!(reserved.state, ReservationState::Reserved);
        assert_eq!(reserved.expires_at, Some(110 + 60));

        // Wrong lease is refused and changes nothing.
        let denied = store.claim_reservation("life", Some("wrong"), Some(reserved.generation), 120);
        assert!(matches!(denied, Err(ReservationError::LeaseMismatch(_))));
        assert_eq!(
            store.reservation("life").unwrap().unwrap().state,
            ReservationState::Reserved
        );

        let starting = store
            .claim_reservation("life", Some("lease-hash"), Some(reserved.generation), 120)
            .unwrap();
        assert_eq!(starting.state, ReservationState::Starting);
        // No second reservation row was created by the claim.
        assert_eq!(store.reservations().unwrap().len(), 1);

        let active = store
            .activate_reservation("life", Some(starting.generation), 130)
            .unwrap();
        assert_eq!(active.state, ReservationState::Active);

        let released = store
            .release_reservation("life", Some(active.generation), 140)
            .unwrap();
        assert_eq!(released.state, ReservationState::Released);
        assert_eq!(released.expires_at, None);
        let generation = released.generation;

        // Duplicate completion: second release is a no-op + diagnostic.
        let again = store
            .release_reservation("life", Some(generation), 150)
            .unwrap();
        assert_eq!(again.state, ReservationState::Released);
        assert_eq!(again.generation, generation);
        assert_eq!(again.diagnostic.as_deref(), Some("duplicate_release"));
        let third = store.release_reservation("life", None, 160).unwrap();
        assert_eq!(third.generation, generation);
    }

    #[test]
    fn stale_generation_completions_are_discarded() {
        let (_directory, mut store) = reservation_store();
        let created = store
            .create_reservation(new_reservation("stale", 10), 0)
            .unwrap();
        let reserved = store.fit_reservation("stale", Some(1), 1).unwrap();
        for result in [
            store.claim_reservation("stale", None, Some(created.generation), 2),
            store.release_reservation("stale", Some(created.generation), 2),
            store.cancel_reservation("stale", Some(99), 2),
        ] {
            assert!(
                matches!(result, Err(ReservationError::StaleGeneration { .. })),
                "{result:?}"
            );
        }
        let persisted = store.reservation("stale").unwrap().unwrap();
        assert_eq!(persisted.state, ReservationState::Reserved);
        assert_eq!(persisted.generation, reserved.generation);
    }

    #[test]
    fn ttl_expires_reserved_but_never_active() {
        let (_directory, mut store) = reservation_store();
        store
            .create_reservation(new_reservation("ttl", 10), 0)
            .unwrap();
        let reserved = store.fit_reservation("ttl", None, 100).unwrap();
        assert_eq!(reserved.expires_at, Some(160));
        // Not yet expired.
        assert!(store.expire_reservations(159).unwrap().is_empty());
        assert!(matches!(
            store.expire_reservation("ttl", None, 159),
            Err(ReservationError::Invalid(_))
        ));
        let expired = store.expire_reservations(160).unwrap();
        assert_eq!(expired.len(), 1);
        assert_eq!(expired[0].state, ReservationState::Expired);
        assert_eq!(expired[0].expires_at, None);

        // An Active reservation outlives its original expiry untouched.
        store
            .create_reservation(new_reservation("live", 10), 0)
            .unwrap();
        store.fit_reservation("live", None, 100).unwrap();
        store.claim_reservation("live", None, None, 110).unwrap();
        store.activate_reservation("live", None, 120).unwrap();
        assert!(store.expire_reservations(10_000).unwrap().is_empty());
        assert_eq!(
            store.reservation("live").unwrap().unwrap().state,
            ReservationState::Active
        );
        assert!(matches!(
            store.expire_reservation("live", None, 10_000),
            Err(ReservationError::InvalidTransition(_))
        ));
    }

    #[test]
    fn cancel_and_evict_paths_follow_the_machine() {
        let (_directory, mut store) = reservation_store();
        store
            .create_reservation(new_reservation("c1", 10), 0)
            .unwrap();
        store.fit_reservation("c1", None, 1).unwrap();
        let cancelled = store.cancel_reservation("c1", None, 2).unwrap();
        assert_eq!(cancelled.state, ReservationState::Released);

        store
            .create_reservation(new_reservation("c2", 10), 0)
            .unwrap();
        store.fit_reservation("c2", None, 1).unwrap();
        store.claim_reservation("c2", None, None, 2).unwrap();
        store.activate_reservation("c2", None, 3).unwrap();
        let evicted = store.evict_reservation("c2", None, 4).unwrap();
        assert_eq!(evicted.state, ReservationState::Evicted);
        // Evicted cannot be released directly; it requeues first.
        assert!(store.release_reservation("c2", None, 5).is_err());
        let queued = store.requeue_reservation("c2", None, 6).unwrap();
        assert_eq!(queued.state, ReservationState::Queued);
    }

    #[test]
    fn capacity_policy_wait_reject_and_restore() {
        let (_directory, mut store) = reservation_store();
        // Tightest budget is T_eff - H = 85 with nothing running.
        let created = store
            .create_reservation(new_reservation("cap", 90), 0)
            .unwrap();
        let unchanged = store
            .apply_capacity_policy(&created, 200, CapacityLostPolicy::Wait, 1, "diag".into())
            .unwrap();
        assert!(unchanged.is_none());

        let lost = store
            .apply_capacity_policy(
                &created,
                85,
                CapacityLostPolicy::Wait,
                2,
                "capacity_lost: tightest".into(),
            )
            .unwrap()
            .unwrap();
        assert_eq!(lost.state, ReservationState::CapacityLost);
        assert_eq!(lost.diagnostic.as_deref(), Some("capacity_lost: tightest"));
        assert_eq!(lost.generation, created.generation + 1);

        // Still lost under wait: no transition.
        assert!(store
            .apply_capacity_policy(&lost, 85, CapacityLostPolicy::Wait, 3, "diag".into())
            .unwrap()
            .is_none());

        // Capacity returns: back to Queued, diagnostic cleared.
        let restored = store
            .apply_capacity_policy(&lost, 1000, CapacityLostPolicy::Wait, 4, "diag".into())
            .unwrap()
            .unwrap();
        assert_eq!(restored.state, ReservationState::Queued);
        assert_eq!(restored.diagnostic, None);

        // Reject: Queued -> CapacityLost -> Rejected.
        let created = store
            .create_reservation(new_reservation("cap2", 90), 0)
            .unwrap();
        let rejected = store
            .apply_capacity_policy(
                &created,
                85,
                CapacityLostPolicy::Reject,
                5,
                "too big".into(),
            )
            .unwrap()
            .unwrap();
        assert_eq!(rejected.state, ReservationState::Rejected);
        assert_eq!(rejected.generation, created.generation + 2);
        assert_eq!(rejected.expires_at, None);
    }

    #[test]
    fn idempotency_replay_conflict_and_pruning() {
        let (_directory, mut store) = reservation_store();
        let first = store
            .create_reservation(
                NewReservation {
                    idempotency_key: Some("key-1".into()),
                    ..new_reservation("idem-base", 100)
                },
                1000,
            )
            .unwrap();
        // Same key + same params replays the stored response (same id),
        // even though the caller passed a different would-be id.
        let replay = store
            .create_reservation(
                NewReservation {
                    idempotency_key: Some("key-1".into()),
                    ..new_reservation("idem-other", 100)
                },
                2000,
            )
            .unwrap();
        assert_eq!(replay.id, first.id);
        assert_eq!(store.reservations().unwrap().len(), 1);

        // Same key + different params is an error and creates nothing.
        let conflict = store.create_reservation(
            NewReservation {
                idempotency_key: Some("key-1".into()),
                ..new_reservation("idem-conflict", 200)
            },
            3000,
        );
        assert!(matches!(
            conflict,
            Err(ReservationError::IdempotencyConflict(_))
        ));
        assert_eq!(store.reservations().unwrap().len(), 1);

        // Standalone store/replay/conflict surface.
        store.idempotency_store("key-2", "h1", "{}", 1000).unwrap();
        store.idempotency_store("key-2", "h1", "{}", 1001).unwrap();
        assert!(matches!(
            store.idempotency_store("key-2", "h2", "{}", 1002),
            Err(ReservationError::IdempotencyConflict(_))
        ));
        assert_eq!(
            store.idempotency_replay("key-2").unwrap(),
            Some(("h1".into(), "{}".into()))
        );

        // Pruning: only rows strictly older than 24 h are removed.
        let cutoff = 1000 + IDEMPOTENCY_RETENTION_S;
        assert_eq!(store.prune_idempotency_keys(cutoff).unwrap(), 0);
        assert_eq!(store.prune_idempotency_keys(cutoff + 1).unwrap(), 2);
        assert_eq!(store.idempotency_replay("key-1").unwrap(), None);

        // Creation also prunes expired keys before inserting.
        store.idempotency_store("stale", "h", "{}", 0).unwrap();
        store
            .create_reservation(
                NewReservation {
                    idempotency_key: Some("fresh".into()),
                    ..new_reservation("after-prune", 1)
                },
                IDEMPOTENCY_RETENTION_S + 1,
            )
            .unwrap();
        assert_eq!(store.idempotency_replay("stale").unwrap(), None);
        assert!(store.idempotency_replay("fresh").unwrap().is_some());
    }

    #[test]
    fn bad_rows_are_diagnostics_not_panics() {
        let (_directory, mut store) = reservation_store();
        store
            .0
            .execute(
                "INSERT INTO reservations (id, generation, state, reserved_bytes, ttl_s,
                     created_at, updated_at) VALUES ('bogus', 1, 'not_a_state', 10, 60, 0, 0)",
                [],
            )
            .unwrap();
        let error = store.reservation("bogus").unwrap_err().to_string();
        assert!(error.contains("unknown reservation state"), "{error}");
        store
            .0
            .execute(
                "INSERT INTO reservations (id, generation, state, reserved_bytes, ttl_s,
                     created_at, updated_at) VALUES ('neg', 1, 'queued', -5, 60, 0, 0)",
                [],
            )
            .unwrap();
        let error = store.reservation("neg").unwrap_err().to_string();
        assert!(error.contains("negative reserved_bytes"), "{error}");
        assert!(matches!(
            store.fit_reservation("bogus", None, 0),
            Err(ReservationError::Invalid(_))
        ));
    }

    #[test]
    fn concurrent_fit_and_cancel_exactly_one_wins() {
        use std::sync::Barrier;
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("db");
        let mut seed = Store::open(&path).unwrap();
        seed.create_reservation(new_reservation("race", 100), 0)
            .unwrap();
        drop(seed);

        let barrier = Barrier::new(2);
        let fit_path = path.clone();
        let cancel_path = path.clone();
        std::thread::scope(|scope| {
            let fits = scope.spawn(|| {
                let mut store = Store::open(&fit_path).unwrap();
                barrier.wait();
                store.fit_reservation("race", Some(1), 10)
            });
            let cancels = scope.spawn(|| {
                let mut store = Store::open(&cancel_path).unwrap();
                barrier.wait();
                store.cancel_reservation("race", Some(1), 10)
            });
            let fit = fits.join().unwrap();
            let cancel = cancels.join().unwrap();
            let wins = usize::from(fit.is_ok()) + usize::from(cancel.is_ok());
            assert_eq!(wins, 1, "fit={fit:?} cancel={cancel:?}");
        });

        let store = Store::open(&path).unwrap();
        let persisted = store.reservation("race").unwrap().unwrap();
        assert_eq!(persisted.generation, 2);
        assert!(matches!(
            persisted.state,
            ReservationState::Reserved | ReservationState::Released
        ));
    }

    #[test]
    fn crash_mid_transaction_keeps_the_last_committed_state() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("db");
        {
            let mut store = Store::open(&path).unwrap();
            store
                .create_reservation(new_reservation("crash", 100), 0)
                .unwrap();
            store.fit_reservation("crash", None, 10).unwrap();
            // Simulate a crash after an uncommitted write: the transaction
            // is dropped without commit and the store with it.
            let tx = store.0.unchecked_transaction().unwrap();
            tx.execute(
                "UPDATE reservations SET state = 'released', generation = 99 WHERE id = 'crash'",
                [],
            )
            .unwrap();
            drop(tx);
        }
        let mut store = Store::open(&path).unwrap();
        let persisted = store.reservation("crash").unwrap().unwrap();
        assert_eq!(persisted.state, ReservationState::Reserved);
        assert_eq!(persisted.generation, 2);
        assert_eq!(persisted.expires_at, Some(70));

        // A committed transition survives a clean reopen, no leaked R
        // beyond the persisted reservation itself.
        store.cancel_reservation("crash", None, 20).unwrap();
        drop(store);
        let store = Store::open(&path).unwrap();
        let persisted = store.reservation("crash").unwrap().unwrap();
        assert_eq!(persisted.state, ReservationState::Released);
        assert_eq!(persisted.expires_at, None);
    }
}
