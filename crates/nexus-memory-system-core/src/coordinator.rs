//! Authoritative FIFO Session Lock & Lease Coordinator + Fencing Token Arbiter.
//!
//! Enforces:
//! 1. Fine-grained per-`session_id` exclusive write leases (different sessions & child subagents
//!    never block each other; concurrent readers remain lock-free via MVCC).
//! 2. Strict arrival-order FIFO arbitration:
//!    - `AcquireMode::InteractiveFailFast`: grants immediately if unlocked; otherwise rejects
//!      immediately (`RejectedLocked`) with full holder provenance and never cuts in line.
//!    - `AcquireMode::QueueFifo`: enqueues into `session_lock_waiters` with monotonic `ticket_seq`
//!      so session-bound scheduled tasks or queued callers acquire in exact FIFO order on release.
//! 3. Re-entrant idempotent renewal for the exact same `(actor_id, owner_pid, proc_start_tag)`
//!    so `UserPromptSubmit` -> `PreToolUse` inside one active Harness turn seamlessly renews TTL.
//! 4. Crash & zombie protection:
//!    - Lease TTL expiry + OS process liveness check (`OsProcessProbe` via `kill(pid, 0)` on Unix)
//!      reclaims dead locks immediately without waiting for TTL timeout.
//!    - Monotonic `u64` `fencing_token` persisted in `coordinator_meta` so tokens never regress
//!      even across daemon restarts.
//!    - `append_fenced` validates active `(lease_id, actor_id, fencing_token)` atomically inside
//!      the same `BEGIN IMMEDIATE` SQLite transaction as event insertion.
//!    - `record_conflict_quarantine` isolates out-of-band/unhooked GUI writes without corrupting
//!      the active lock-holder's main event chain.

use crate::store::{EventDraft, EventStore, StoreError};
use crate::SessionEvent;
use rusqlite::{params, OptionalExtension, Transaction, TransactionBehavior};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

pub const DEFAULT_LEASE_TTL_MS: i64 = 30_000;
pub const DEFAULT_WAIT_TIMEOUT_MS: i64 = 300_000;

/// Abstraction over OS process liveness so unit/chaos tests can deterministically simulate `SIGKILL`.
pub trait ProcessLivenessProbe: Send + Sync {
    fn is_process_alive(&self, pid: u32, proc_start_tag: Option<&str>) -> bool;
}

/// Real OS process probe (`kill(pid, 0)` on Unix; conservative `true` fallback elsewhere, relying on TTL).
#[derive(Debug, Default, Clone, Copy)]
pub struct OsProcessProbe;

impl ProcessLivenessProbe for OsProcessProbe {
    fn is_process_alive(&self, pid: u32, _proc_start_tag: Option<&str>) -> bool {
        if pid == 0 {
            return false;
        }
        #[cfg(unix)]
        {
            if pid > i32::MAX as u32 {
                return false;
            }
            // SAFETY: `libc::kill(pid, 0)` performs kernel error/permission checks without sending a signal.
            let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
            if rc == 0 {
                return true;
            }
            let err = std::io::Error::last_os_error();
            // EPERM means the process exists under another UID; ESRCH means no such process.
            err.raw_os_error() == Some(libc::EPERM)
        }
        #[cfg(not(unix))]
        {
            let _ = pid;
            true
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AcquireMode {
    InteractiveFailFast,
    QueueFifo,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AcquireRequest {
    pub session_id: String,
    pub actor_id: String,
    pub harness_id: String,
    pub owner_pid: Option<u32>,
    pub proc_start_tag: Option<String>,
    pub mode: AcquireMode,
    pub lease_ttl_ms: i64,
    pub wait_timeout_ms: i64,
    pub now_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionLease {
    pub session_id: String,
    pub lease_id: String,
    pub fencing_token: String,
    pub actor_id: String,
    pub harness_id: String,
    pub owner_pid: Option<u32>,
    pub proc_start_tag: Option<String>,
    pub acquired_at_ms: i64,
    pub heartbeat_at_ms: i64,
    pub expires_at_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum AcquireOutcome {
    Granted {
        lease: SessionLease,
        reentrant_renewed: bool,
    },
    Queued {
        ticket_id: String,
        ticket_seq: i64,
        queue_position: usize,
        holder: SessionLease,
    },
    RejectedLocked {
        holder: SessionLease,
        queued_waiters: usize,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum TicketPollOutcome {
    Promoted {
        lease: SessionLease,
    },
    Waiting {
        queue_position: usize,
        holder: SessionLease,
    },
    ExpiredOrMissing,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuarantinedConflict {
    pub conflict_id: String,
    pub session_id: String,
    pub source_harness: String,
    pub source_actor_id: String,
    pub attempted_fencing_token: Option<String>,
    pub active_holder_actor: Option<String>,
    pub active_fencing_token: Option<String>,
    pub reason: String,
    pub raw_payload_json: String,
    pub recorded_at_ms: i64,
}

pub(crate) fn allocate_next_fencing_token(tx: &Transaction<'_>) -> Result<String, StoreError> {
    tx.execute(
        "INSERT INTO coordinator_meta(meta_key, int_value) VALUES ('fencing_epoch', 1)
         ON CONFLICT(meta_key) DO UPDATE SET int_value = coordinator_meta.int_value + 1",
        [],
    )?;
    let epoch: i64 = tx.query_row(
        "SELECT int_value FROM coordinator_meta WHERE meta_key = 'fencing_epoch'",
        [],
        |r| r.get(0),
    )?;
    Ok(epoch.to_string())
}

/// Pick a valid fencing token for an unfenced background/ingest write on `session_id`.
///
/// If `session_id` currently has a live exclusive lease whose `fencing_token` is still
/// `>=` the session head event's `fencing_token`, reuse that active lease's token instead
/// of allocating a higher monotonic epoch. Otherwise an unfenced sibling/mesh backfill
/// (e.g. during `run_session_mesh_discovery_pass`) would advance `session_events.fencing_token`
/// past the live lock holder in `session_locks`, causing subsequent `append_fenced` calls by
/// the valid lease holder to fail with `ProtocolError("stale fencing_token")` until the lease
/// expires.
pub(crate) fn select_unfenced_write_token(
    tx: &Transaction<'_>,
    session_id: &str,
    now_ms: i64,
    probe: &dyn ProcessLivenessProbe,
) -> Result<String, StoreError> {
    if let Some(active) = reap_and_promote_in_tx(tx, session_id, now_ms, probe)? {
        if let Ok(lease_tok) = active.fencing_token.parse::<u64>() {
            let head_tok: u64 = tx
                .query_row(
                    "SELECT CAST(json_extract(event_json, '$.fencing_token') AS TEXT)
                     FROM session_events
                     WHERE session_id = ?1
                     ORDER BY sequence DESC
                     LIMIT 1",
                    [session_id],
                    |r| r.get::<_, Option<String>>(0),
                )
                .optional()?
                .flatten()
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(0);
            if lease_tok >= head_tok {
                return Ok(active.fencing_token);
            }
        }
    }
    allocate_next_fencing_token(tx)
}

fn deterministic_handle(
    prefix: &str,
    session_id: &str,
    actor_id: &str,
    token: &str,
    now_ms: i64,
) -> String {
    let mut hasher = Sha256::new();
    hasher.update(prefix.as_bytes());
    hasher.update(b":");
    hasher.update(session_id.as_bytes());
    hasher.update(b":");
    hasher.update(actor_id.as_bytes());
    hasher.update(b":");
    hasher.update(token.as_bytes());
    hasher.update(b":");
    hasher.update(now_ms.to_string().as_bytes());
    let hex = format!("{:x}", hasher.finalize());
    format!("{prefix}_{}", &hex[..24])
}

fn read_active_lease(
    tx: &Transaction<'_>,
    session_id: &str,
) -> Result<Option<SessionLease>, StoreError> {
    tx.query_row(
        "SELECT session_id, lease_id, fencing_token, actor_id, harness_id, owner_pid, proc_start_tag,
                acquired_at_ms, heartbeat_at_ms, expires_at_ms
         FROM session_locks WHERE session_id = ?1",
        [session_id],
        |r| {
            let pid_opt: Option<i64> = r.get(5)?;
            Ok(SessionLease {
                session_id: r.get(0)?,
                lease_id: r.get(1)?,
                fencing_token: r.get(2)?,
                actor_id: r.get(3)?,
                harness_id: r.get(4)?,
                owner_pid: pid_opt.map(|p| p as u32),
                proc_start_tag: r.get(6)?,
                acquired_at_ms: r.get(7)?,
                heartbeat_at_ms: r.get(8)?,
                expires_at_ms: r.get(9)?,
            })
        },
    )
    .optional()
    .map_err(StoreError::from)
}

/// Reap expired or dead-PID waiters and active lock for `session_id`; if the active lock becomes free
/// and a valid FIFO waiter is waiting at the head of `session_lock_waiters`, promote it atomically!
pub(crate) fn reap_and_promote_in_tx(
    tx: &Transaction<'_>,
    session_id: &str,
    now_ms: i64,
    probe: &dyn ProcessLivenessProbe,
) -> Result<Option<SessionLease>, StoreError> {
    // 1. Prune expired or dead-PID queued waiters for this session
    let waiters: Vec<(i64, Option<i64>, Option<String>, i64)> = {
        let mut stmt = tx.prepare(
            "SELECT ticket_seq, owner_pid, proc_start_tag, wait_expires_at_ms
             FROM session_lock_waiters WHERE session_id = ?1 ORDER BY ticket_seq ASC",
        )?;
        let rows = stmt.query_map([session_id], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
        })?;
        let mut v = Vec::new();
        for row in rows {
            v.push(row?);
        }
        v
    };
    for (seq, pid_opt, start_tag, wait_exp) in waiters {
        let dead_pid = pid_opt
            .map(|p| !probe.is_process_alive(p as u32, start_tag.as_deref()))
            .unwrap_or(false);
        if now_ms >= wait_exp || dead_pid {
            tx.execute(
                "DELETE FROM session_lock_waiters WHERE ticket_seq = ?1",
                [seq],
            )?;
        }
    }

    // 2. Check active lock liveness & TTL
    if let Some(current) = read_active_lease(tx, session_id)? {
        let expired = now_ms >= current.expires_at_ms;
        let dead = current
            .owner_pid
            .map(|pid| !probe.is_process_alive(pid, current.proc_start_tag.as_deref()))
            .unwrap_or(false);
        if !expired && !dead {
            return Ok(Some(current));
        }
        tx.execute(
            "DELETE FROM session_locks WHERE session_id = ?1",
            [session_id],
        )?;
    }

    // 3. Active lock is free: promote strict FIFO head waiter if one exists
    type HeadWaiterRow = (
        i64,
        String,
        String,
        String,
        Option<i64>,
        Option<String>,
        i64,
    );
    let head_waiter: Option<HeadWaiterRow> = tx
        .query_row(
            "SELECT ticket_seq, ticket_id, actor_id, harness_id, owner_pid, proc_start_tag, lease_ttl_ms
             FROM session_lock_waiters WHERE session_id = ?1 ORDER BY ticket_seq ASC LIMIT 1",
            [session_id],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                ))
            },
        )
        .optional()?;

    if let Some((seq, ticket_id, actor_id, harness_id, pid_opt, start_tag, ttl_ms)) = head_waiter {
        tx.execute(
            "DELETE FROM session_lock_waiters WHERE ticket_seq = ?1",
            [seq],
        )?;
        let token = allocate_next_fencing_token(tx)?;
        // Bind promoted lease_id deterministically to ticket_id so poll_ticket can locate it!
        let lease_id = format!("lease_from_{ticket_id}");
        let expires_at_ms = now_ms + ttl_ms.max(1_000);
        tx.execute(
            "INSERT INTO session_locks(
                session_id, lease_id, fencing_token, actor_id, harness_id, owner_pid, proc_start_tag,
                acquired_at_ms, heartbeat_at_ms, expires_at_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?8, ?9)",
            params![
                session_id,
                lease_id,
                token,
                actor_id,
                harness_id,
                pid_opt,
                start_tag,
                now_ms,
                expires_at_ms
            ],
        )?;
        return read_active_lease(tx, session_id);
    }

    Ok(None)
}

impl EventStore {
    /// Acquire or renew an exclusive session write lock with strict FIFO fairness.
    pub fn acquire_session_lock(
        &mut self,
        req: AcquireRequest,
        probe: &dyn ProcessLivenessProbe,
    ) -> Result<AcquireOutcome, StoreError> {
        if req.session_id.trim().is_empty() || req.actor_id.trim().is_empty() {
            return Err(StoreError::State(
                "session_id and actor_id must be non-empty".into(),
            ));
        }
        let ttl_ms = if req.lease_ttl_ms > 0 {
            req.lease_ttl_ms
        } else {
            DEFAULT_LEASE_TTL_MS
        };
        let wait_ms = if req.wait_timeout_ms > 0 {
            req.wait_timeout_ms
        } else {
            DEFAULT_WAIT_TIMEOUT_MS
        };

        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;

        if let Some(holder) = reap_and_promote_in_tx(&tx, &req.session_id, req.now_ms, probe)? {
            // Re-entrant renewal for the exact same live owner (e.g. UserPromptSubmit -> PreToolUse)
            let same_owner = holder.actor_id == req.actor_id
                && holder.harness_id == req.harness_id
                && holder.owner_pid == req.owner_pid
                && holder.proc_start_tag == req.proc_start_tag;
            if same_owner {
                let new_exp = req.now_ms + ttl_ms;
                tx.execute(
                    "UPDATE session_locks SET heartbeat_at_ms = ?1, expires_at_ms = ?2 WHERE lease_id = ?3",
                    params![req.now_ms, new_exp, holder.lease_id],
                )?;
                let updated = read_active_lease(&tx, &req.session_id)?.unwrap();
                tx.commit()?;
                return Ok(AcquireOutcome::Granted {
                    lease: updated,
                    reentrant_renewed: true,
                });
            }

            let queued_waiters: i64 = tx.query_row(
                "SELECT COUNT(*) FROM session_lock_waiters WHERE session_id = ?1",
                [&req.session_id],
                |r| r.get(0),
            )?;

            match req.mode {
                AcquireMode::InteractiveFailFast => {
                    tx.commit()?;
                    return Ok(AcquireOutcome::RejectedLocked {
                        holder,
                        queued_waiters: queued_waiters as usize,
                    });
                }
                AcquireMode::QueueFifo => {
                    let seed = allocate_next_fencing_token(&tx)?;
                    let ticket_id = deterministic_handle(
                        "tkt",
                        &req.session_id,
                        &req.actor_id,
                        &seed,
                        req.now_ms,
                    );
                    tx.execute(
                        "INSERT INTO session_lock_waiters(
                            ticket_id, session_id, actor_id, harness_id, owner_pid, proc_start_tag,
                            lease_ttl_ms, enqueued_at_ms, wait_expires_at_ms
                         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                        params![
                            ticket_id,
                            req.session_id,
                            req.actor_id,
                            req.harness_id,
                            req.owner_pid.map(|p| p as i64),
                            req.proc_start_tag,
                            ttl_ms,
                            req.now_ms,
                            req.now_ms + wait_ms
                        ],
                    )?;
                    let ticket_seq = tx.last_insert_rowid();
                    let pos: i64 = tx.query_row(
                        "SELECT COUNT(*) FROM session_lock_waiters WHERE session_id = ?1 AND ticket_seq <= ?2",
                        params![req.session_id, ticket_seq],
                        |r| r.get(0),
                    )?;
                    tx.commit()?;
                    return Ok(AcquireOutcome::Queued {
                        ticket_id,
                        ticket_seq,
                        queue_position: pos as usize,
                        holder,
                    });
                }
            }
        }

        // Session is unlocked and has zero waiters: grant immediately!
        let token = allocate_next_fencing_token(&tx)?;
        let lease_id =
            deterministic_handle("lease", &req.session_id, &req.actor_id, &token, req.now_ms);
        let expires_at_ms = req.now_ms + ttl_ms;
        tx.execute(
            "INSERT INTO session_locks(
                session_id, lease_id, fencing_token, actor_id, harness_id, owner_pid, proc_start_tag,
                acquired_at_ms, heartbeat_at_ms, expires_at_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?8, ?9)",
            params![
                req.session_id,
                lease_id,
                token,
                req.actor_id,
                req.harness_id,
                req.owner_pid.map(|p| p as i64),
                req.proc_start_tag,
                req.now_ms,
                expires_at_ms
            ],
        )?;
        let lease = read_active_lease(&tx, &req.session_id)?.unwrap();
        tx.commit()?;
        Ok(AcquireOutcome::Granted {
            lease,
            reentrant_renewed: false,
        })
    }

    /// Poll a queued FIFO ticket (promotes automatically if the previous holder expired/died).
    pub fn poll_fifo_ticket(
        &mut self,
        session_id: &str,
        ticket_id: &str,
        now_ms: i64,
        probe: &dyn ProcessLivenessProbe,
    ) -> Result<TicketPollOutcome, StoreError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let holder = reap_and_promote_in_tx(&tx, session_id, now_ms, probe)?;
        let expected_lease_id = format!("lease_from_{ticket_id}");
        if let Some(active) = holder {
            if active.lease_id == expected_lease_id {
                tx.commit()?;
                return Ok(TicketPollOutcome::Promoted { lease: active });
            }
            let seq_opt: Option<i64> = tx
                .query_row(
                    "SELECT ticket_seq FROM session_lock_waiters WHERE ticket_id = ?1 AND session_id = ?2",
                    params![ticket_id, session_id],
                    |r| r.get(0),
                )
                .optional()?;
            if let Some(seq) = seq_opt {
                let pos: i64 = tx.query_row(
                    "SELECT COUNT(*) FROM session_lock_waiters WHERE session_id = ?1 AND ticket_seq <= ?2",
                    params![session_id, seq],
                    |r| r.get(0),
                )?;
                tx.commit()?;
                return Ok(TicketPollOutcome::Waiting {
                    queue_position: pos as usize,
                    holder: active,
                });
            }
        }
        tx.commit()?;
        Ok(TicketPollOutcome::ExpiredOrMissing)
    }

    /// Extend an active lease's heartbeat TTL (fenced by `lease_id`).
    pub fn heartbeat_session_lock(
        &mut self,
        session_id: &str,
        lease_id: &str,
        ttl_ms: i64,
        now_ms: i64,
        probe: &dyn ProcessLivenessProbe,
    ) -> Result<SessionLease, StoreError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let current = reap_and_promote_in_tx(&tx, session_id, now_ms, probe)?;
        let Some(active) = current else {
            return Err(StoreError::FencedOut(format!(
                "no active lock on session {session_id}"
            )));
        };
        if active.lease_id != lease_id {
            return Err(StoreError::FencedOut(format!(
                "lease {lease_id} superseded by active lease {} (fencing_token={})",
                active.lease_id, active.fencing_token
            )));
        }
        let exp = now_ms + ttl_ms.max(1_000);
        tx.execute(
            "UPDATE session_locks SET heartbeat_at_ms = ?1, expires_at_ms = ?2 WHERE lease_id = ?3",
            params![now_ms, exp, lease_id],
        )?;
        let updated = read_active_lease(&tx, session_id)?.unwrap();
        tx.commit()?;
        Ok(updated)
    }

    /// Release an active lease (matching `lease_id` OR matching `(actor_id, owner_pid)` for Stop hooks)
    /// and immediately promote the next FIFO waiter if queued!
    pub fn release_session_lock(
        &mut self,
        session_id: &str,
        lease_id: Option<&str>,
        actor_id: Option<&str>,
        owner_pid: Option<u32>,
        now_ms: i64,
        probe: &dyn ProcessLivenessProbe,
    ) -> Result<Option<SessionLease>, StoreError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Some(current) = read_active_lease(&tx, session_id)? {
            let matches_lease = lease_id.map(|id| id == current.lease_id).unwrap_or(false);
            let matches_owner = actor_id
                .map(|a| {
                    a == current.actor_id && (owner_pid.is_none() || owner_pid == current.owner_pid)
                })
                .unwrap_or(false);
            if !matches_lease && !matches_owner {
                return Err(StoreError::FencedOut(format!(
                    "caller cannot release session {session_id} held by {} (lease={})",
                    current.actor_id, current.lease_id
                )));
            }
            tx.execute(
                "DELETE FROM session_locks WHERE session_id = ?1",
                [session_id],
            )?;
        }
        let next_holder = reap_and_promote_in_tx(&tx, session_id, now_ms, probe)?;
        tx.commit()?;
        Ok(next_holder)
    }

    /// Administrative force-unlock: bumps the monotonic fencing epoch so the evicted holder
    /// is guaranteed to be fenced out on any late write, then promotes the FIFO head if queued.
    pub fn force_unlock_session(
        &mut self,
        session_id: &str,
        now_ms: i64,
        probe: &dyn ProcessLivenessProbe,
    ) -> Result<(String, Option<SessionLease>), StoreError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "DELETE FROM session_locks WHERE session_id = ?1",
            [session_id],
        )?;
        let new_fence = allocate_next_fencing_token(&tx)?;
        let promoted = reap_and_promote_in_tx(&tx, session_id, now_ms, probe)?;
        tx.commit()?;
        Ok((new_fence, promoted))
    }

    /// List all currently live session locks across the store (reaping dead/expired ones first).
    pub fn list_active_locks(
        &mut self,
        now_ms: i64,
        probe: &dyn ProcessLivenessProbe,
    ) -> Result<Vec<SessionLease>, StoreError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let sids: Vec<String> = {
            let mut stmt = tx.prepare(
                "SELECT session_id FROM session_locks UNION SELECT DISTINCT session_id FROM session_lock_waiters",
            )?;
            let rows = stmt.query_map([], |r| r.get(0))?;
            let mut v = Vec::new();
            for row in rows {
                v.push(row?);
            }
            v
        };
        let mut active = Vec::new();
        for sid in sids {
            if let Some(lease) = reap_and_promote_in_tx(&tx, &sid, now_ms, probe)? {
                active.push(lease);
            }
        }
        tx.commit()?;
        Ok(active)
    }

    /// Append a canonical event ONLY if `(lease_id, draft.actor_id, draft.fencing_token)` matches
    /// the live exclusive lease on `draft.session_id` inside the same `BEGIN IMMEDIATE` transaction!
    pub fn append_fenced(
        &mut self,
        lease_id: &str,
        draft: EventDraft,
        now_ms: i64,
        probe: &dyn ProcessLivenessProbe,
    ) -> Result<SessionEvent, StoreError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let active = reap_and_promote_in_tx(&tx, &draft.session_id, now_ms, probe)?;
        let Some(holder) = active else {
            return Err(StoreError::FencedOut(format!(
                "session {} has no active write lease",
                draft.session_id
            )));
        };
        if holder.lease_id != lease_id {
            return Err(StoreError::FencedOut(format!(
                "lease {lease_id} is no longer active on session {} (holder={}, lease={})",
                draft.session_id, holder.actor_id, holder.lease_id
            )));
        }
        if holder.actor_id != draft.actor_id {
            return Err(StoreError::FencedOut(format!(
                "actor {} does not match lease owner {}",
                draft.actor_id, holder.actor_id
            )));
        }
        if holder.fencing_token != draft.fencing_token {
            return Err(StoreError::FencedOut(format!(
                "draft fencing_token {} != active lease fencing_token {}",
                draft.fencing_token, holder.fencing_token
            )));
        }
        // Extend lease heartbeat on write progress
        if now_ms + DEFAULT_LEASE_TTL_MS > holder.expires_at_ms {
            tx.execute(
                "UPDATE session_locks SET heartbeat_at_ms = ?1, expires_at_ms = ?2 WHERE lease_id = ?3",
                params![now_ms, now_ms + DEFAULT_LEASE_TTL_MS, lease_id],
            )?;
        }
        let event = Self::append_in_tx(&tx, draft)?;
        tx.commit()?;
        Ok(event)
    }

    /// Quarantine an out-of-band / unhooked conflicting write so zero user text is lost
    /// AND the active lock-holder's canonical chain remains 100% uncorrupted!
    #[allow(clippy::too_many_arguments)]
    pub fn record_conflict_quarantine(
        &mut self,
        session_id: &str,
        source_harness: &str,
        source_actor_id: &str,
        attempted_fencing_token: Option<&str>,
        reason: &str,
        raw_payload: &BTreeMap<String, Value>,
        now_ms: i64,
    ) -> Result<QuarantinedConflict, StoreError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let holder = read_active_lease(&tx, session_id)?;
        let seed = allocate_next_fencing_token(&tx)?;
        let conflict_id = deterministic_handle("qconf", session_id, source_actor_id, &seed, now_ms);
        let raw_json = serde_json::to_string(raw_payload)
            .map_err(|e| StoreError::State(format!("serialize conflict payload: {e}")))?;
        let active_actor = holder.as_ref().map(|h| h.actor_id.clone());
        let active_tok = holder.as_ref().map(|h| h.fencing_token.clone());
        tx.execute(
            "INSERT INTO quarantined_conflicts(
                conflict_id, session_id, source_harness, source_actor_id, attempted_fencing_token,
                active_holder_actor, active_fencing_token, reason, raw_payload_json, recorded_at_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![
                conflict_id,
                session_id,
                source_harness,
                source_actor_id,
                attempted_fencing_token,
                active_actor,
                active_tok,
                reason,
                raw_json,
                now_ms
            ],
        )?;
        tx.commit()?;
        Ok(QuarantinedConflict {
            conflict_id,
            session_id: session_id.into(),
            source_harness: source_harness.into(),
            source_actor_id: source_actor_id.into(),
            attempted_fencing_token: attempted_fencing_token.map(Into::into),
            active_holder_actor: active_actor,
            active_fencing_token: active_tok,
            reason: reason.into(),
            raw_payload_json: raw_json,
            recorded_at_ms: now_ms,
        })
    }

    pub fn list_quarantined_conflicts(
        &self,
        session_id: &str,
    ) -> Result<Vec<QuarantinedConflict>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT conflict_id, session_id, source_harness, source_actor_id, attempted_fencing_token,
                    active_holder_actor, active_fencing_token, reason, raw_payload_json, recorded_at_ms
             FROM quarantined_conflicts WHERE session_id = ?1 ORDER BY recorded_at_ms ASC",
        )?;
        let rows = stmt.query_map([session_id], |r| {
            Ok(QuarantinedConflict {
                conflict_id: r.get(0)?,
                session_id: r.get(1)?,
                source_harness: r.get(2)?,
                source_actor_id: r.get(3)?,
                attempted_fencing_token: r.get(4)?,
                active_holder_actor: r.get(5)?,
                active_fencing_token: r.get(6)?,
                reason: r.get(7)?,
                raw_payload_json: r.get(8)?,
                recorded_at_ms: r.get(9)?,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }
}
