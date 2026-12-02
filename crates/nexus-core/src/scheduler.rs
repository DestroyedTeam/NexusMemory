//! Authoritative Single-Active-Executor Scheduler & Slot Idempotency Ledger (`nexus.schedule.v1`).
//!
//! Prevents the "Thundering Herd / 5x Duplicate Execution" problem across Harnesses:
//! 1. Imported/registered schedules always start `enabled = false` until explicitly approved.
//! 2. Each schedule has a single `active_executor_harness` (`nexus_central` or `native_delegated`);
//!    all non-owner Harnesses receive read-only `enabled: false` shadow projections.
//! 3. `claim_schedule_slot` enforces `UNIQUE(schedule_id, scheduled_slot_utc)` idempotency AND
//!    coordinates with the FIFO Session Lock when `session_mode == "bound_session"`.

use crate::coordinator::{
    allocate_next_fencing_token, reap_and_promote_in_tx, AcquireMode, AcquireOutcome,
    AcquireRequest, ProcessLivenessProbe, TicketPollOutcome, DEFAULT_LEASE_TTL_MS,
    DEFAULT_WAIT_TIMEOUT_MS,
};
use crate::resources::redact_text;
use crate::store::{EventDraft, EventStore, StoreError};
use crate::time_util::{epoch_ms_to_rfc3339, now_rfc3339_utc};
use rusqlite::{params, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScheduleDispatchReport {
    pub promoted_from_queue: usize,
    pub dispatched: usize,
    pub completed: usize,
    pub failed: usize,
    pub skipped_unconfigured: usize,
    pub run_ids: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScheduleDefinition {
    pub schedule_id: String,
    pub name: String,
    pub trigger_kind: String, // cron | interval | fixed_time | once | webhook
    pub trigger_expr: String,
    pub timezone: String,
    pub session_mode: String, // fresh_session | bound_session
    pub bound_session_id: Option<String>,
    pub workspace_cwd: Option<String>,
    pub prompt_template: String,
    pub on_lock_conflict: String, // queue_fifo | defer | skip | fork_fresh
    pub ownership_mode: String,   // nexus_central | native_delegated
    pub active_executor_harness: String,
    pub enabled: bool,
    pub approved_at_ms: Option<i64>,
    pub updated_at_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScheduleRunRecord {
    pub run_id: String,
    pub schedule_id: String,
    pub scheduled_slot_utc: String,
    pub executor_harness: String,
    pub target_session_id: Option<String>,
    pub lease_id: Option<String>,
    pub fencing_token: Option<String>,
    pub state: String, // claimed | queued_on_lock | skipped_busy | dispatched | accepted | completed | failed | cancelled
    pub detail: Option<String>,
    pub claimed_at_ms: i64,
    pub updated_at_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum SlotClaimOutcome {
    Claimed {
        run: ScheduleRunRecord,
    },
    QueuedOnSessionLock {
        run: ScheduleRunRecord,
        ticket_id: String,
        queue_position: usize,
    },
    SkippedSessionBusy {
        run: ScheduleRunRecord,
        holder_actor: String,
    },
    DuplicateSlotAlreadyRecorded {
        existing: ScheduleRunRecord,
    },
    RejectedNotEnabledOrWrongExecutor {
        reason: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HarnessScheduleProjection {
    pub schedule_id: String,
    pub name: String,
    pub target_harness: String,
    pub enabled_in_target: bool,
    pub is_shadow_projection: bool,
    pub trigger_kind: String,
    pub trigger_expr: String,
    pub timezone: String,
}

impl EventStore {
    /// Register or update a schedule definition. Newly registered schedules ALWAYS start disabled
    /// unless already approved & explicitly enabled via `approve_and_set_schedule_enabled`.
    pub fn register_schedule(
        &mut self,
        mut def: ScheduleDefinition,
        now_ms: i64,
    ) -> Result<ScheduleDefinition, StoreError> {
        if def.schedule_id.trim().is_empty() || def.active_executor_harness.trim().is_empty() {
            return Err(StoreError::State(
                "schedule_id and active_executor_harness are required".into(),
            ));
        }
        if !matches!(
            def.trigger_kind.as_str(),
            "cron" | "interval" | "fixed_time" | "once" | "webhook"
        ) {
            return Err(StoreError::State(format!(
                "unsupported trigger_kind: {}",
                def.trigger_kind
            )));
        }
        if !matches!(def.session_mode.as_str(), "fresh_session" | "bound_session") {
            return Err(StoreError::State(format!(
                "unsupported session_mode: {}",
                def.session_mode
            )));
        }
        if def.session_mode == "bound_session"
            && def.bound_session_id.as_deref().unwrap_or("").is_empty()
        {
            return Err(StoreError::State(
                "bound_session mode requires bound_session_id".into(),
            ));
        }
        if !matches!(
            def.on_lock_conflict.as_str(),
            "queue_fifo" | "defer" | "skip" | "fork_fresh"
        ) {
            return Err(StoreError::State(format!(
                "unsupported on_lock_conflict: {}",
                def.on_lock_conflict
            )));
        }
        if !matches!(
            def.ownership_mode.as_str(),
            "nexus_central" | "native_delegated"
        ) {
            return Err(StoreError::State(format!(
                "unsupported ownership_mode: {}",
                def.ownership_mode
            )));
        }
        // Mandatory safety rule: never auto-enable on registration without explicit approval!
        def.enabled = false;
        def.approved_at_ms = None;
        def.updated_at_ms = now_ms;

        self.conn.execute(
            "INSERT INTO schedules(
                schedule_id, name, trigger_kind, trigger_expr, timezone, session_mode, bound_session_id,
                workspace_cwd, prompt_template, on_lock_conflict, ownership_mode, active_executor_harness,
                enabled, approved_at_ms, updated_at_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, 0, NULL, ?13)
             ON CONFLICT(schedule_id) DO UPDATE SET
                name = excluded.name,
                trigger_kind = excluded.trigger_kind,
                trigger_expr = excluded.trigger_expr,
                timezone = excluded.timezone,
                session_mode = excluded.session_mode,
                bound_session_id = excluded.bound_session_id,
                workspace_cwd = excluded.workspace_cwd,
                prompt_template = excluded.prompt_template,
                on_lock_conflict = excluded.on_lock_conflict,
                ownership_mode = excluded.ownership_mode,
                active_executor_harness = excluded.active_executor_harness,
                enabled = 0,
                approved_at_ms = NULL,
                updated_at_ms = excluded.updated_at_ms",
            params![
                def.schedule_id,
                def.name,
                def.trigger_kind,
                def.trigger_expr,
                def.timezone,
                def.session_mode,
                def.bound_session_id,
                def.workspace_cwd,
                def.prompt_template,
                def.on_lock_conflict,
                def.ownership_mode,
                def.active_executor_harness,
                now_ms
            ],
        )?;
        Ok(def)
    }

    /// Explicitly approve a schedule and set its single active executor & enabled state.
    pub fn approve_schedule(
        &mut self,
        schedule_id: &str,
        active_executor_harness: &str,
        enabled: bool,
        now_ms: i64,
    ) -> Result<ScheduleDefinition, StoreError> {
        let updated = self.conn.execute(
            "UPDATE schedules
             SET active_executor_harness = ?1,
                 enabled = ?2,
                 approved_at_ms = CASE WHEN ?2 = 1 THEN ?3 ELSE approved_at_ms END,
                 updated_at_ms = ?3
             WHERE schedule_id = ?4",
            params![
                active_executor_harness,
                if enabled { 1 } else { 0 },
                now_ms,
                schedule_id
            ],
        )?;
        if updated == 0 {
            return Err(StoreError::NotFound(format!(
                "unknown schedule_id: {schedule_id}"
            )));
        }
        self.get_schedule(schedule_id)?
            .ok_or_else(|| StoreError::NotFound(schedule_id.into()))
    }

    pub fn get_schedule(
        &self,
        schedule_id: &str,
    ) -> Result<Option<ScheduleDefinition>, StoreError> {
        self.conn
            .query_row(
                "SELECT schedule_id, name, trigger_kind, trigger_expr, timezone, session_mode, bound_session_id,
                        workspace_cwd, prompt_template, on_lock_conflict, ownership_mode, active_executor_harness,
                        enabled, approved_at_ms, updated_at_ms
                 FROM schedules WHERE schedule_id = ?1",
                [schedule_id],
                |r| {
                    let en: i64 = r.get(12)?;
                    Ok(ScheduleDefinition {
                        schedule_id: r.get(0)?,
                        name: r.get(1)?,
                        trigger_kind: r.get(2)?,
                        trigger_expr: r.get(3)?,
                        timezone: r.get(4)?,
                        session_mode: r.get(5)?,
                        bound_session_id: r.get(6)?,
                        workspace_cwd: r.get(7)?,
                        prompt_template: r.get(8)?,
                        on_lock_conflict: r.get(9)?,
                        ownership_mode: r.get(10)?,
                        active_executor_harness: r.get(11)?,
                        enabled: en != 0,
                        approved_at_ms: r.get(13)?,
                        updated_at_ms: r.get(14)?,
                    })
                },
            )
            .optional()
            .map_err(StoreError::from)
    }

    pub fn list_schedules(&self) -> Result<Vec<ScheduleDefinition>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT schedule_id, name, trigger_kind, trigger_expr, timezone, session_mode, bound_session_id,
                    workspace_cwd, prompt_template, on_lock_conflict, ownership_mode, active_executor_harness,
                    enabled, approved_at_ms, updated_at_ms
             FROM schedules ORDER BY schedule_id ASC",
        )?;
        let rows = stmt.query_map([], |r| {
            let en: i64 = r.get(12)?;
            Ok(ScheduleDefinition {
                schedule_id: r.get(0)?,
                name: r.get(1)?,
                trigger_kind: r.get(2)?,
                trigger_expr: r.get(3)?,
                timezone: r.get(4)?,
                session_mode: r.get(5)?,
                bound_session_id: r.get(6)?,
                workspace_cwd: r.get(7)?,
                prompt_template: r.get(8)?,
                on_lock_conflict: r.get(9)?,
                ownership_mode: r.get(10)?,
                active_executor_harness: r.get(11)?,
                enabled: en != 0,
                approved_at_ms: r.get(13)?,
                updated_at_ms: r.get(14)?,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// Project a schedule for `target_harness` enforcing the Single-Active-Executor rule:
    /// ONLY when `ownership_mode == "native_delegated"` AND `active_executor_harness == target_harness`
    /// AND `enabled == true` is `enabled_in_target` true; EVERY other Harness gets a disabled shadow!
    pub fn project_schedule_for_harness(
        &self,
        schedule_id: &str,
        target_harness: &str,
    ) -> Result<HarnessScheduleProjection, StoreError> {
        let sched = self
            .get_schedule(schedule_id)?
            .ok_or_else(|| StoreError::NotFound(format!("unknown schedule: {schedule_id}")))?;
        let is_delegated_owner = sched.ownership_mode == "native_delegated"
            && sched.active_executor_harness == target_harness;
        let enabled_in_target = sched.enabled && is_delegated_owner;
        Ok(HarnessScheduleProjection {
            schedule_id: sched.schedule_id,
            name: sched.name,
            target_harness: target_harness.into(),
            enabled_in_target,
            is_shadow_projection: !is_delegated_owner,
            trigger_kind: sched.trigger_kind,
            trigger_expr: sched.trigger_expr,
            timezone: sched.timezone,
        })
    }

    /// Idempotently claim a `(schedule_id, scheduled_slot_utc)` firing slot and coordinate
    /// with the FIFO Session Lock when `session_mode == "bound_session"`.
    pub fn claim_schedule_slot(
        &mut self,
        schedule_id: &str,
        scheduled_slot_utc: &str,
        caller_executor_harness: &str,
        now_ms: i64,
        probe: &dyn ProcessLivenessProbe,
    ) -> Result<SlotClaimOutcome, StoreError> {
        let sched = self
            .get_schedule(schedule_id)?
            .ok_or_else(|| StoreError::NotFound(format!("unknown schedule: {schedule_id}")))?;

        if !sched.enabled || sched.approved_at_ms.is_none() {
            return Ok(SlotClaimOutcome::RejectedNotEnabledOrWrongExecutor {
                reason: format!("schedule {schedule_id} is disabled or unapproved"),
            });
        }
        if sched.active_executor_harness != caller_executor_harness {
            return Ok(SlotClaimOutcome::RejectedNotEnabledOrWrongExecutor {
                reason: format!(
                    "caller {caller_executor_harness} is not the active executor ({})",
                    sched.active_executor_harness
                ),
            });
        }

        // Check existing slot run first (idempotency guard!)
        if let Some(existing) = self.get_schedule_run_by_slot(schedule_id, scheduled_slot_utc)? {
            return Ok(SlotClaimOutcome::DuplicateSlotAlreadyRecorded { existing });
        }

        let mut hasher = Sha256::new();
        hasher.update(schedule_id.as_bytes());
        hasher.update(b"::");
        hasher.update(scheduled_slot_utc.as_bytes());
        let slot_hex = format!("{:x}", hasher.finalize());
        let run_id = format!("srun_{}", &slot_hex[..24]);
        let actor_id = format!("scheduler:{caller_executor_harness}:{schedule_id}");

        // Determine target session & acquire lock!
        if sched.session_mode == "fresh_session" {
            let fresh_sid = format!("sess_sched_{}", &slot_hex[..16]);
            let acq = self.acquire_session_lock(
                AcquireRequest {
                    session_id: fresh_sid.clone(),
                    actor_id,
                    harness_id: caller_executor_harness.into(),
                    owner_pid: None,
                    proc_start_tag: None,
                    mode: AcquireMode::InteractiveFailFast,
                    lease_ttl_ms: DEFAULT_LEASE_TTL_MS,
                    wait_timeout_ms: DEFAULT_WAIT_TIMEOUT_MS,
                    now_ms,
                },
                probe,
            )?;
            let AcquireOutcome::Granted { lease, .. } = acq else {
                return Err(StoreError::State(
                    "fresh_session lock unexpectedly contended".into(),
                ));
            };
            let run = self.insert_schedule_run_atomic(ScheduleRunRecord {
                run_id,
                schedule_id: schedule_id.into(),
                scheduled_slot_utc: scheduled_slot_utc.into(),
                executor_harness: caller_executor_harness.into(),
                target_session_id: Some(fresh_sid),
                lease_id: Some(lease.lease_id),
                fencing_token: Some(lease.fencing_token),
                state: "claimed".into(),
                detail: None,
                claimed_at_ms: now_ms,
                updated_at_ms: now_ms,
            })?;
            return Ok(SlotClaimOutcome::Claimed { run });
        }

        // Bound session mode: coordinate with active human/agent turns!
        let bound_sid = sched
            .bound_session_id
            .clone()
            .ok_or_else(|| StoreError::State("missing bound_session_id".into()))?;

        let mode = if sched.on_lock_conflict == "queue_fifo" {
            AcquireMode::QueueFifo
        } else {
            AcquireMode::InteractiveFailFast
        };
        let acq = self.acquire_session_lock(
            AcquireRequest {
                session_id: bound_sid.clone(),
                actor_id,
                harness_id: caller_executor_harness.into(),
                owner_pid: None,
                proc_start_tag: None,
                mode,
                lease_ttl_ms: DEFAULT_LEASE_TTL_MS,
                wait_timeout_ms: DEFAULT_WAIT_TIMEOUT_MS,
                now_ms,
            },
            probe,
        )?;

        match acq {
            AcquireOutcome::Granted { lease, .. } => {
                let run = self.insert_schedule_run_atomic(ScheduleRunRecord {
                    run_id,
                    schedule_id: schedule_id.into(),
                    scheduled_slot_utc: scheduled_slot_utc.into(),
                    executor_harness: caller_executor_harness.into(),
                    target_session_id: Some(bound_sid),
                    lease_id: Some(lease.lease_id),
                    fencing_token: Some(lease.fencing_token),
                    state: "claimed".into(),
                    detail: None,
                    claimed_at_ms: now_ms,
                    updated_at_ms: now_ms,
                })?;
                Ok(SlotClaimOutcome::Claimed { run })
            }
            AcquireOutcome::Queued {
                ticket_id,
                queue_position,
                holder,
                ..
            } => {
                let run = self.insert_schedule_run_atomic(ScheduleRunRecord {
                    run_id,
                    schedule_id: schedule_id.into(),
                    scheduled_slot_utc: scheduled_slot_utc.into(),
                    executor_harness: caller_executor_harness.into(),
                    target_session_id: Some(bound_sid),
                    lease_id: None,
                    fencing_token: None,
                    state: "queued_on_lock".into(),
                    detail: Some(format!(
                        "ticket={ticket_id};pos={queue_position};holder={}",
                        holder.actor_id
                    )),
                    claimed_at_ms: now_ms,
                    updated_at_ms: now_ms,
                })?;
                Ok(SlotClaimOutcome::QueuedOnSessionLock {
                    run,
                    ticket_id,
                    queue_position,
                })
            }
            AcquireOutcome::RejectedLocked { holder, .. } => {
                if sched.on_lock_conflict == "fork_fresh" {
                    let forked_sid = format!("{bound_sid}_fork_{}", &slot_hex[..10]);
                    let tx = self
                        .conn
                        .transaction_with_behavior(TransactionBehavior::Immediate)?;
                    let _ = reap_and_promote_in_tx(&tx, &forked_sid, now_ms, probe)?;
                    let tok = allocate_next_fencing_token(&tx)?;
                    let lid = format!("lease_sched_fork_{}", &slot_hex[..16]);
                    tx.execute(
                        "INSERT INTO session_locks(
                            session_id, lease_id, fencing_token, actor_id, harness_id, owner_pid, proc_start_tag,
                            acquired_at_ms, heartbeat_at_ms, expires_at_ms
                         ) VALUES (?1, ?2, ?3, ?4, ?5, NULL, NULL, ?6, ?6, ?7)",
                        params![
                            forked_sid,
                            lid,
                            tok,
                            format!("scheduler:{caller_executor_harness}:{schedule_id}"),
                            caller_executor_harness,
                            now_ms,
                            now_ms + DEFAULT_LEASE_TTL_MS
                        ],
                    )?;
                    tx.commit()?;
                    let run = self.insert_schedule_run_atomic(ScheduleRunRecord {
                        run_id,
                        schedule_id: schedule_id.into(),
                        scheduled_slot_utc: scheduled_slot_utc.into(),
                        executor_harness: caller_executor_harness.into(),
                        target_session_id: Some(forked_sid),
                        lease_id: Some(lid),
                        fencing_token: Some(tok),
                        state: "claimed".into(),
                        detail: Some(format!("forked_from_busy={bound_sid}")),
                        claimed_at_ms: now_ms,
                        updated_at_ms: now_ms,
                    })?;
                    return Ok(SlotClaimOutcome::Claimed { run });
                }

                let state = if sched.on_lock_conflict == "defer" {
                    "deferred_busy"
                } else {
                    "skipped_busy"
                };
                let holder_actor = holder.actor_id.clone();
                let run = self.insert_schedule_run_atomic(ScheduleRunRecord {
                    run_id,
                    schedule_id: schedule_id.into(),
                    scheduled_slot_utc: scheduled_slot_utc.into(),
                    executor_harness: caller_executor_harness.into(),
                    target_session_id: Some(bound_sid),
                    lease_id: None,
                    fencing_token: None,
                    state: state.into(),
                    detail: Some(format!("busy_holder={holder_actor}")),
                    claimed_at_ms: now_ms,
                    updated_at_ms: now_ms,
                })?;
                Ok(SlotClaimOutcome::SkippedSessionBusy { run, holder_actor })
            }
        }
    }

    fn insert_schedule_run_atomic(
        &mut self,
        rec: ScheduleRunRecord,
    ) -> Result<ScheduleRunRecord, StoreError> {
        let inserted = self.conn.execute(
            "INSERT OR IGNORE INTO schedule_runs(
                run_id, schedule_id, scheduled_slot_utc, executor_harness, target_session_id,
                lease_id, fencing_token, state, detail, claimed_at_ms, updated_at_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            params![
                rec.run_id,
                rec.schedule_id,
                rec.scheduled_slot_utc,
                rec.executor_harness,
                rec.target_session_id,
                rec.lease_id,
                rec.fencing_token,
                rec.state,
                rec.detail,
                rec.claimed_at_ms,
                rec.updated_at_ms
            ],
        )?;
        if inserted == 0 {
            return self
                .get_schedule_run_by_slot(&rec.schedule_id, &rec.scheduled_slot_utc)?
                .ok_or_else(|| StoreError::State("slot race missing run".into()));
        }
        Ok(rec)
    }

    pub fn update_schedule_run_state(
        &mut self,
        run_id: &str,
        new_state: &str,
        detail: Option<&str>,
        now_ms: i64,
    ) -> Result<ScheduleRunRecord, StoreError> {
        if !matches!(
            new_state,
            "dispatched" | "accepted" | "completed" | "failed" | "cancelled" | "delivery_unknown"
        ) {
            return Err(StoreError::State(format!(
                "invalid schedule run state transition: {new_state}"
            )));
        }
        let n = self.conn.execute(
            "UPDATE schedule_runs SET state = ?1, detail = COALESCE(?2, detail), updated_at_ms = ?3 WHERE run_id = ?4",
            params![new_state, detail, now_ms, run_id],
        )?;
        if n == 0 {
            return Err(StoreError::NotFound(format!("unknown run_id: {run_id}")));
        }
        self.conn
            .query_row(
                "SELECT run_id, schedule_id, scheduled_slot_utc, executor_harness, target_session_id,
                        lease_id, fencing_token, state, detail, claimed_at_ms, updated_at_ms
                 FROM schedule_runs WHERE run_id = ?1",
                [run_id],
                |r| {
                    Ok(ScheduleRunRecord {
                        run_id: r.get(0)?,
                        schedule_id: r.get(1)?,
                        scheduled_slot_utc: r.get(2)?,
                        executor_harness: r.get(3)?,
                        target_session_id: r.get(4)?,
                        lease_id: r.get(5)?,
                        fencing_token: r.get(6)?,
                        state: r.get(7)?,
                        detail: r.get(8)?,
                        claimed_at_ms: r.get(9)?,
                        updated_at_ms: r.get(10)?,
                    })
                },
            )
            .map_err(StoreError::from)
    }

    pub fn get_schedule_run_by_slot(
        &self,
        schedule_id: &str,
        scheduled_slot_utc: &str,
    ) -> Result<Option<ScheduleRunRecord>, StoreError> {
        self.conn
            .query_row(
                "SELECT run_id, schedule_id, scheduled_slot_utc, executor_harness, target_session_id,
                        lease_id, fencing_token, state, detail, claimed_at_ms, updated_at_ms
                 FROM schedule_runs WHERE schedule_id = ?1 AND scheduled_slot_utc = ?2",
                params![schedule_id, scheduled_slot_utc],
                |r| {
                    Ok(ScheduleRunRecord {
                        run_id: r.get(0)?,
                        schedule_id: r.get(1)?,
                        scheduled_slot_utc: r.get(2)?,
                        executor_harness: r.get(3)?,
                        target_session_id: r.get(4)?,
                        lease_id: r.get(5)?,
                        fencing_token: r.get(6)?,
                        state: r.get(7)?,
                        detail: r.get(8)?,
                        claimed_at_ms: r.get(9)?,
                        updated_at_ms: r.get(10)?,
                    })
                },
            )
            .optional()
            .map_err(StoreError::from)
    }

    pub fn list_schedule_runs(
        &self,
        schedule_id: Option<&str>,
    ) -> Result<Vec<ScheduleRunRecord>, StoreError> {
        let mut out = Vec::new();
        let sql = if schedule_id.is_some() {
            "SELECT run_id, schedule_id, scheduled_slot_utc, executor_harness, target_session_id,
                    lease_id, fencing_token, state, detail, claimed_at_ms, updated_at_ms
             FROM schedule_runs WHERE schedule_id = ?1 ORDER BY claimed_at_ms DESC"
        } else {
            "SELECT run_id, schedule_id, scheduled_slot_utc, executor_harness, target_session_id,
                    lease_id, fencing_token, state, detail, claimed_at_ms, updated_at_ms
             FROM schedule_runs ORDER BY claimed_at_ms DESC"
        };
        let mut stmt = self.conn.prepare(sql)?;
        let map_row = |r: &rusqlite::Row<'_>| -> rusqlite::Result<ScheduleRunRecord> {
            Ok(ScheduleRunRecord {
                run_id: r.get(0)?,
                schedule_id: r.get(1)?,
                scheduled_slot_utc: r.get(2)?,
                executor_harness: r.get(3)?,
                target_session_id: r.get(4)?,
                lease_id: r.get(5)?,
                fencing_token: r.get(6)?,
                state: r.get(7)?,
                detail: r.get(8)?,
                claimed_at_ms: r.get(9)?,
                updated_at_ms: r.get(10)?,
            })
        };
        if let Some(sid) = schedule_id {
            for r in stmt.query_map([sid], map_row)? {
                out.push(r?);
            }
        } else {
            for r in stmt.query_map([], map_row)? {
                out.push(r?);
            }
        }
        Ok(out)
    }

    /// Evaluate all enabled `nexus_central` schedules (`interval` / `once`) and idempotently claim any
    /// due execution slots via `claim_schedule_slot` (respecting approval gate & FIFO session locks).
    pub fn tick_due_schedules(
        &mut self,
        now_ms: i64,
        probe: &dyn ProcessLivenessProbe,
    ) -> Result<usize, StoreError> {
        let schedules = self.list_schedules()?;
        let mut newly_claimed = 0usize;
        for sched in schedules {
            if !sched.enabled || sched.ownership_mode != "nexus_central" {
                continue;
            }
            let due_slot: Option<String> = match sched.trigger_kind.as_str() {
                "interval" => parse_interval_expr_ms(&sched.trigger_expr).and_then(|every_ms| {
                    if every_ms <= 0 {
                        return None;
                    }
                    let slot_ms = (now_ms / every_ms) * every_ms;
                    crate::time_util::epoch_ms_to_rfc3339(slot_ms).ok()
                }),
                "once" => crate::time_util::rfc3339_to_epoch_ms(&sched.trigger_expr)
                    .ok()
                    .filter(|&run_at| run_at <= now_ms)
                    .map(|_| sched.trigger_expr.clone()),
                _ => None,
            };
            let Some(slot_utc) = due_slot else { continue };
            match self.claim_schedule_slot(
                &sched.schedule_id,
                &slot_utc,
                &sched.active_executor_harness,
                now_ms,
                probe,
            )? {
                SlotClaimOutcome::Claimed { .. } | SlotClaimOutcome::QueuedOnSessionLock { .. } => {
                    newly_claimed += 1;
                }
                _ => {}
            }
        }
        Ok(newly_claimed)
    }

    /// Poll any `queued_on_lock` schedule runs against the FIFO lock queue; whenever a run's
    /// ticket reaches the head of the queue, promote it cleanly to `claimed` with its new lease!
    pub fn promote_queued_schedule_runs(
        &mut self,
        now_ms: i64,
        probe: &dyn ProcessLivenessProbe,
    ) -> Result<usize, StoreError> {
        let queued: Vec<ScheduleRunRecord> = self
            .list_schedule_runs(None)?
            .into_iter()
            .filter(|r| r.state == "queued_on_lock")
            .collect();
        let mut promoted = 0usize;
        for run in queued {
            let Some(sid) = run.target_session_id.as_deref() else {
                continue;
            };
            let Some(ticket_id) = run
                .detail
                .as_deref()
                .and_then(|d| {
                    d.strip_prefix("ticket=")
                        .and_then(|rest| rest.split(';').next())
                        .or_else(|| d.strip_prefix("fifo_ticket="))
                })
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            match self.poll_fifo_ticket(sid, ticket_id, now_ms, probe)? {
                TicketPollOutcome::Promoted { lease } => {
                    self.conn.execute(
                        "UPDATE schedule_runs
                         SET state = 'claimed',
                             lease_id = ?1,
                             fencing_token = ?2,
                             detail = 'promoted_from_fifo_queue',
                             updated_at_ms = ?3
                         WHERE run_id = ?4",
                        params![lease.lease_id, lease.fencing_token, now_ms, run.run_id],
                    )?;
                    promoted += 1;
                }
                TicketPollOutcome::ExpiredOrMissing => {
                    let _ = self.update_schedule_run_state(
                        &run.run_id,
                        "failed",
                        Some("fifo_wait_ticket_expired"),
                        now_ms,
                    );
                }
                TicketPollOutcome::Waiting { .. } => {}
            }
        }
        Ok(promoted)
    }

    /// Execute claimed `nexus_central` schedule runs as bounded subprocesses, enforcing workspace CWD
    /// validation, bound-session fencing tokens, output secret redaction, canonical audit recording,
    /// and deterministic lease cleanup!
    pub fn dispatch_claimed_schedules(
        &mut self,
        runner_override: Option<&Path>,
        timeout_ms: u64,
        now_ms: i64,
        probe: &dyn ProcessLivenessProbe,
    ) -> Result<ScheduleDispatchReport, StoreError> {
        let mut report = ScheduleDispatchReport {
            promoted_from_queue: self.promote_queued_schedule_runs(now_ms, probe)?,
            ..Default::default()
        };

        let claimed_runs: Vec<ScheduleRunRecord> = self
            .list_schedule_runs(None)?
            .into_iter()
            .filter(|r| r.state == "claimed")
            .collect();

        let env_runner = std::env::var("NEXUS_SCHEDULE_RUNNER_BIN")
            .ok()
            .filter(|s| !s.trim().is_empty());
        let allow_live_cli = std::env::var("NEXUS_SCHEDULE_ALLOW_LIVE_CLI")
            .map(|v| matches!(v.trim(), "1" | "true" | "yes"))
            .unwrap_or(false);

        for run in claimed_runs.into_iter().rev() {
            let Some(sched) = self.get_schedule(&run.schedule_id)? else {
                continue;
            };
            if !sched.enabled || sched.ownership_mode != "nexus_central" {
                continue;
            }

            // 1. Validate workspace_cwd if configured (fail cleanly instead of executing in wrong dir!)
            if let Some(ref cwd_str) = sched.workspace_cwd {
                let trimmed = cwd_str.trim();
                if !trimmed.is_empty() && !Path::new(trimmed).is_dir() {
                    let detail = format!("invalid workspace_cwd (directory missing): {trimmed}");
                    let _ = self.update_schedule_run_state(
                        &run.run_id,
                        "failed",
                        Some(&detail),
                        now_ms,
                    );
                    if let (Some(sid), Some(lid)) = (&run.target_session_id, &run.lease_id) {
                        let _ =
                            self.release_session_lock(sid, Some(lid), None, None, now_ms, probe);
                    }
                    report.failed += 1;
                    report.run_ids.push(run.run_id);
                    continue;
                }
            }

            // 2. Resolve deterministic executable + args (never invokes a shell string!)
            let resolved_cmd: Option<(String, Vec<String>)> = if let Some(ov) = runner_override {
                Some((
                    ov.to_string_lossy().into_owned(),
                    vec![sched.active_executor_harness.clone()],
                ))
            } else if let Some(ref er) = env_runner {
                Some((er.clone(), vec![sched.active_executor_harness.clone()]))
            } else if allow_live_cli {
                match sched.active_executor_harness.as_str() {
                    "claude-code" => Some((
                        "claude".into(),
                        vec!["-p".into(), "--no-session-persistence".into()],
                    )),
                    "codex" | "codex-cli" => Some(("codex".into(), vec!["exec".into()])),
                    "gemini-cli" | "gemini" => Some(("gemini".into(), vec!["-p".into()])),
                    "pi" => Some(("pi".into(), vec!["-p".into()])),
                    "goose" => Some(("goose".into(), vec!["run".into(), "-t".into()])),
                    _ => None,
                }
            } else {
                None
            };

            let Some((program, args)) = resolved_cmd else {
                report.skipped_unconfigured += 1;
                continue;
            };

            // 3. Transition `claimed -> dispatched` BEFORE spawning (at-most-once crash audit!)
            self.update_schedule_run_state(
                &run.run_id,
                "dispatched",
                Some(&format!("spawning:{program}")),
                now_ms,
            )?;
            report.dispatched += 1;

            let mut cmd = Command::new(&program);
            cmd.args(&args)
                .env("NEXUS_SCHEDULE_ID", &sched.schedule_id)
                .env("NEXUS_RUN_ID", &run.run_id)
                .env("NEXUS_SLOT_UTC", &run.scheduled_slot_utc)
                .env("NEXUS_EXECUTOR_HARNESS", &sched.active_executor_harness)
                .env("NEXUS_PROMPT", &sched.prompt_template)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            if let Some(ref sid) = run.target_session_id {
                cmd.env("NEXUS_SESSION_ID", sid);
            }
            if let Some(ref tok) = run.fencing_token {
                cmd.env("NEXUS_FENCING_TOKEN", tok);
            }
            if let Some(ref cwd_str) = sched.workspace_cwd {
                let t = cwd_str.trim();
                if !t.is_empty() {
                    cmd.current_dir(t);
                }
            }

            let exec_result: Result<(bool, String), String> = match cmd.spawn() {
                Ok(mut child) => {
                    if let Some(mut stdin) = child.stdin.take() {
                        let _ = stdin.write_all(sched.prompt_template.as_bytes());
                    }
                    let deadline = Instant::now() + Duration::from_millis(timeout_ms.max(100));
                    let mut timed_out = false;
                    let status = loop {
                        match child.try_wait() {
                            Ok(Some(st)) => break Some(st),
                            Ok(None) => {
                                if Instant::now() >= deadline {
                                    timed_out = true;
                                    let _ = child.kill();
                                    let _ = child.wait();
                                    break None;
                                }
                                std::thread::sleep(Duration::from_millis(15));
                            }
                            Err(_) => break None,
                        }
                    };
                    let mut out_buf = String::new();
                    if let Some(mut so) = child.stdout.take() {
                        let _ = so.read_to_string(&mut out_buf);
                    }
                    let mut err_buf = String::new();
                    if let Some(mut se) = child.stderr.take() {
                        let _ = se.read_to_string(&mut err_buf);
                    }
                    let combined = if err_buf.trim().is_empty() {
                        out_buf
                    } else if out_buf.trim().is_empty() {
                        err_buf
                    } else {
                        format!("{out_buf}\n[stderr] {err_buf}")
                    };
                    let truncated: String = combined.chars().take(2048).collect();
                    let (redacted_out, _) = redact_text(&truncated);
                    if timed_out {
                        Ok((
                            false,
                            format!("timeout after {timeout_ms}ms: {redacted_out}"),
                        ))
                    } else if let Some(st) = status {
                        Ok((
                            st.success(),
                            format!("exit={}: {}", st.code().unwrap_or(-1), redacted_out.trim()),
                        ))
                    } else {
                        Ok((false, format!("wait_failed: {}", redacted_out.trim())))
                    }
                }
                Err(e) => Err(format!("spawn '{program}' failed: {e}")),
            };

            let (ok, detail_msg) = match exec_result {
                Ok((s, d)) => (s, d),
                Err(e) => (false, e),
            };

            // 4. Record redacted execution result into canonical session (fenced when bound!)
            let audit_sid = run
                .target_session_id
                .clone()
                .unwrap_or_else(|| format!("sched-run-{}", run.run_id));
            let mut ev_payload = BTreeMap::new();
            ev_payload.insert("role".into(), Value::String("assistant".into()));
            ev_payload.insert(
                "text".into(),
                Value::String(format!(
                    "[Schedule '{}' slot {} ({})] {}",
                    sched.name,
                    run.scheduled_slot_utc,
                    if ok { "completed" } else { "failed" },
                    detail_msg
                )),
            );
            ev_payload.insert(
                "schedule_id".into(),
                Value::String(sched.schedule_id.clone()),
            );
            ev_payload.insert("run_id".into(), Value::String(run.run_id.clone()));
            let ev_draft = EventDraft {
                event_id: format!("sched-exec-{}", run.run_id),
                session_id: audit_sid.clone(),
                actor_id: format!(
                    "scheduler:{}:{}",
                    sched.active_executor_harness, sched.schedule_id
                ),
                fencing_token: run.fencing_token.clone().unwrap_or_else(|| "1".into()),
                event_type: "message.appended".into(),
                recorded_at: epoch_ms_to_rfc3339(now_ms).unwrap_or_else(|_| now_rfc3339_utc()),
                payload: ev_payload,
            };
            if let Some(ref lid) = run.lease_id {
                let _ = self.append_fenced(lid, ev_draft, now_ms, probe);
                let _ = self.release_session_lock(&audit_sid, Some(lid), None, None, now_ms, probe);
            } else {
                let _ = self.append_next(ev_draft);
            }

            let final_state = if ok { "completed" } else { "failed" };
            let _ =
                self.update_schedule_run_state(&run.run_id, final_state, Some(&detail_msg), now_ms);
            if ok {
                report.completed += 1;
            } else {
                report.failed += 1;
            }
            report.run_ids.push(run.run_id);
        }

        Ok(report)
    }
}

fn parse_interval_expr_ms(expr: &str) -> Option<i64> {
    let t = expr.trim().to_ascii_lowercase();
    if let Some(s) = t.strip_suffix("ms") {
        s.trim().parse::<i64>().ok()
    } else if let Some(s) = t.strip_suffix('s') {
        s.trim()
            .parse::<i64>()
            .ok()
            .map(|v| v.saturating_mul(1_000))
    } else if let Some(s) = t.strip_suffix('m') {
        s.trim()
            .parse::<i64>()
            .ok()
            .map(|v| v.saturating_mul(60_000))
    } else if let Some(s) = t.strip_suffix('h') {
        s.trim()
            .parse::<i64>()
            .ok()
            .map(|v| v.saturating_mul(3_600_000))
    } else {
        t.parse::<i64>().ok()
    }
}
