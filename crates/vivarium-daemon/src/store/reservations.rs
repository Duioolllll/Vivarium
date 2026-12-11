//! Reservation machine persistence, TTL, and idempotency keys.

use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use vivarium_core::config::CapacityLostPolicy;
use vivarium_core::runtime_model::{
    reservation_transition, InvalidTransition, ReservationEvent, ReservationState,
};

use super::Store;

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
pub(super) fn reservation_state_from_name(
    name: &str,
) -> Result<ReservationState, ReservationError> {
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

pub(super) fn resolve_ttl(ttl_s: Option<i64>) -> i64 {
    match ttl_s {
        Some(value) if value > 0 => value.min(RESERVATION_TTL_MAX_S),
        _ => RESERVATION_TTL_DEFAULT_S,
    }
}

pub(super) fn random_reservation_id() -> Result<String, ReservationError> {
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

pub(super) type ReservationRow = (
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
    pub(super) fn reservation_from_row(
        row: ReservationRow,
    ) -> Result<ReservationRecord, ReservationError> {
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
    pub(super) fn reservation_row(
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
    pub(super) fn transition(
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

    /// Terminalize a never-launched (or failed-to-launch) row with the
    /// event the frozen machine allows from its current state:
    /// Starting -> LaunchFailed; Requested/Queued/Reserved/
    /// CapacityLost -> Cancel. Other states are rejected by the
    /// machine and surface as errors to the caller.
    pub fn fail_or_cancel_reservation(
        &mut self,
        record: &ReservationRecord,
        now: i64,
        diagnostic: Option<String>,
    ) -> Result<ReservationRecord, ReservationError> {
        match record.state {
            ReservationState::Starting => self.fail_reservation(
                &record.id,
                Some(record.generation),
                now,
                diagnostic,
            ),
            _ => self.transition_reservation(
                &record.id,
                ReservationEvent::Cancel,
                Some(record.generation),
                now,
                diagnostic,
            ),
        }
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
