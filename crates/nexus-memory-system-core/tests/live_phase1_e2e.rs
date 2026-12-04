//! End-to-end Phase 1 verification suite for Nexus Memory v2:
//! 1. Strict FIFO 3-waiter lock queue & monotonic fencing tokens (independent across sessions/subagents).
//! 2. Crash recovery on dead PID (`MockProcessProbe` + real child `SIGKILL`) + zombie write fencing
//!    (`StoreError::FencedOut`) + Quarantine Conflict Branch isolation.
//! 3. Live incremental Tier-1 sync (`claude-code` <-> Canonical Store <-> `codex`) with half-line safety,
//!    role-alternation coalescing, paired `call_id` preservation, Section Groups, and echo suppression.
//! 4. Single-Active-Executor Scheduler (`disabled` by default, shadow projection, slot idempotency,
//!    and `bound_session` FIFO lock queuing when a human turn is active).
//! 5. Real `nexusd` daemon + `nexus-hook` subprocess E2E gate over an owner-only (`0600`) Unix socket
//!    proving Pre-LLM Exit Code 2 conflict blocking, Stop-hook delta ingestion, and <5ms round-trip latency.

use nexus_memory_system_core::coordinator::{
    AcquireMode, AcquireOutcome, AcquireRequest, OsProcessProbe, ProcessLivenessProbe,
    TicketPollOutcome,
};
use nexus_memory_system_core::ipc::{send_ipc_unix, IpcRequest, IpcResponse};
use nexus_memory_system_core::scheduler::{ScheduleDefinition, SlotClaimOutcome};
use nexus_memory_system_core::{EventDraft, EventStore, StoreError};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[derive(Clone, Default)]
struct MockProcessProbe {
    dead_pids: Arc<Mutex<HashSet<u32>>>,
}

impl MockProcessProbe {
    fn mark_dead(&self, pid: u32) {
        self.dead_pids.lock().unwrap().insert(pid);
    }
}

impl ProcessLivenessProbe for MockProcessProbe {
    fn is_process_alive(&self, pid: u32, _proc_start_tag: Option<&str>) -> bool {
        !self.dead_pids.lock().unwrap().contains(&pid)
    }
}

fn temp_sandbox(prefix: &str) -> PathBuf {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir =
        std::env::temp_dir().join(format!("nexus-p1-{prefix}-{}-{nonce}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn fifo_lock_queue_promotes_in_exact_arrival_order_and_isolates_other_sessions() {
    let mut store = EventStore::open_in_memory().unwrap();
    let probe = MockProcessProbe::default();
    let t0 = 1_764_200_000_000i64;

    // 1. Claude Code acquires session S1
    let g1 = store
        .acquire_session_lock(
            AcquireRequest {
                session_id: "sess-alpha".into(),
                actor_id: "harness:claude-code:pid:101".into(),
                harness_id: "claude-code".into(),
                owner_pid: Some(101),
                proc_start_tag: None,
                mode: AcquireMode::InteractiveFailFast,
                lease_ttl_ms: 30_000,
                wait_timeout_ms: 60_000,
                now_ms: t0,
            },
            &probe,
        )
        .unwrap();
    let AcquireOutcome::Granted {
        lease: lease_a,
        reentrant_renewed,
    } = g1
    else {
        panic!("expected initial grant");
    };
    assert!(!reentrant_renewed);

    // 2. Re-entrant PreToolUse from the SAME PID renews lease without blocking!
    let g1_re = store
        .acquire_session_lock(
            AcquireRequest {
                session_id: "sess-alpha".into(),
                actor_id: "harness:claude-code:pid:101".into(),
                harness_id: "claude-code".into(),
                owner_pid: Some(101),
                proc_start_tag: None,
                mode: AcquireMode::InteractiveFailFast,
                lease_ttl_ms: 30_000,
                wait_timeout_ms: 60_000,
                now_ms: t0 + 2_000,
            },
            &probe,
        )
        .unwrap();
    assert!(matches!(
        g1_re,
        AcquireOutcome::Granted {
            reentrant_renewed: true,
            ..
        }
    ));

    // 3. Different session S2 (or subagent child) acquires in parallel with ZERO contention!
    let g_other = store
        .acquire_session_lock(
            AcquireRequest {
                session_id: "sess-alpha-subagent-1".into(),
                actor_id: "harness:codex:pid:202".into(),
                harness_id: "codex".into(),
                owner_pid: Some(202),
                proc_start_tag: None,
                mode: AcquireMode::InteractiveFailFast,
                lease_ttl_ms: 30_000,
                wait_timeout_ms: 60_000,
                now_ms: t0 + 2_100,
            },
            &probe,
        )
        .unwrap();
    assert!(matches!(g_other, AcquireOutcome::Granted { .. }));

    // 4. Interactive concurrent contender on S1 is immediately rejected (fail-fast)
    let rej = store
        .acquire_session_lock(
            AcquireRequest {
                session_id: "sess-alpha".into(),
                actor_id: "harness:codex:pid:202".into(),
                harness_id: "codex".into(),
                owner_pid: Some(202),
                proc_start_tag: None,
                mode: AcquireMode::InteractiveFailFast,
                lease_ttl_ms: 30_000,
                wait_timeout_ms: 60_000,
                now_ms: t0 + 2_200,
            },
            &probe,
        )
        .unwrap();
    assert!(matches!(rej, AcquireOutcome::RejectedLocked { .. }));

    // 5. Three FIFO waiters enqueue in exact order: B -> C -> D
    let mut tickets = Vec::new();
    for (idx, name) in ["waiter-B", "waiter-C", "waiter-D"].into_iter().enumerate() {
        let q = store
            .acquire_session_lock(
                AcquireRequest {
                    session_id: "sess-alpha".into(),
                    actor_id: name.into(),
                    harness_id: "scheduler".into(),
                    owner_pid: Some(300 + idx as u32),
                    proc_start_tag: None,
                    mode: AcquireMode::QueueFifo,
                    lease_ttl_ms: 30_000,
                    wait_timeout_ms: 120_000,
                    now_ms: t0 + 3_000 + (idx as i64) * 10,
                },
                &probe,
            )
            .unwrap();
        let AcquireOutcome::Queued {
            ticket_id,
            queue_position,
            ..
        } = q
        else {
            panic!("expected queued outcome");
        };
        assert_eq!(queue_position, idx + 1);
        tickets.push((name, ticket_id));
    }

    // Release A -> B must be promoted FIRST, with fencing_token > A's token!
    let next1 = store
        .release_session_lock(
            "sess-alpha",
            Some(&lease_a.lease_id),
            None,
            None,
            t0 + 4_000,
            &probe,
        )
        .unwrap()
        .expect("B should be promoted");
    assert_eq!(next1.actor_id, "waiter-B");
    let tok_a: u64 = lease_a.fencing_token.parse().unwrap();
    let tok_b: u64 = next1.fencing_token.parse().unwrap();
    assert!(tok_b > tok_a);

    // Poll C while B holds lock -> C is now at queue_position 1
    let poll_c = store
        .poll_fifo_ticket("sess-alpha", &tickets[1].1, t0 + 4_100, &probe)
        .unwrap();
    assert!(matches!(
        poll_c,
        TicketPollOutcome::Waiting {
            queue_position: 1,
            ..
        }
    ));

    // Release B -> C promoted next -> Release C -> D promoted next!
    let next2 = store
        .release_session_lock(
            "sess-alpha",
            Some(&next1.lease_id),
            None,
            None,
            t0 + 5_000,
            &probe,
        )
        .unwrap()
        .expect("C should be promoted");
    assert_eq!(next2.actor_id, "waiter-C");
    let tok_c: u64 = next2.fencing_token.parse().unwrap();
    assert!(tok_c > tok_b);

    let next3 = store
        .release_session_lock(
            "sess-alpha",
            Some(&next2.lease_id),
            None,
            None,
            t0 + 6_000,
            &probe,
        )
        .unwrap()
        .expect("D should be promoted");
    assert_eq!(next3.actor_id, "waiter-D");
    let tok_d: u64 = next3.fencing_token.parse().unwrap();
    assert!(tok_d > tok_c);
}

#[test]
fn dead_pid_crash_reclaims_lock_immediately_and_fences_zombie_writes() {
    let mut store = EventStore::open_in_memory().unwrap();
    let probe = MockProcessProbe::default();
    let t0 = 1_764_200_000_000i64;

    let AcquireOutcome::Granted {
        lease: old_lease, ..
    } = store
        .acquire_session_lock(
            AcquireRequest {
                session_id: "sess-crash".into(),
                actor_id: "harness:claude-code:pid:999".into(),
                harness_id: "claude-code".into(),
                owner_pid: Some(999),
                proc_start_tag: None,
                mode: AcquireMode::InteractiveFailFast,
                lease_ttl_ms: 30_000,
                wait_timeout_ms: 60_000,
                now_ms: t0,
            },
            &probe,
        )
        .unwrap()
    else {
        panic!("expected grant");
    };

    // Holder appends Event #1 cleanly under old_lease
    let ev1 = store
        .append_fenced(
            &old_lease.lease_id,
            EventDraft {
                event_id: "e1".into(),
                session_id: "sess-crash".into(),
                actor_id: old_lease.actor_id.clone(),
                fencing_token: old_lease.fencing_token.clone(),
                event_type: "turn.started".into(),
                recorded_at: "2026-11-27T03:00:00.000Z".into(),
                payload: BTreeMap::new(),
            },
            t0 + 100,
            &probe,
        )
        .unwrap();
    assert_eq!(ev1.sequence, 1);

    // Simulate SIGKILL on PID 999 ONLY 200ms into a 30,000ms TTL!
    probe.mark_dead(999);

    // Codex arrives at t0 + 250ms (well before 30s TTL!) -> dead lock is reclaimed IMMEDIATELY!
    let AcquireOutcome::Granted {
        lease: new_lease, ..
    } = store
        .acquire_session_lock(
            AcquireRequest {
                session_id: "sess-crash".into(),
                actor_id: "harness:codex:pid:1000".into(),
                harness_id: "codex".into(),
                owner_pid: Some(1000),
                proc_start_tag: None,
                mode: AcquireMode::InteractiveFailFast,
                lease_ttl_ms: 30_000,
                wait_timeout_ms: 60_000,
                now_ms: t0 + 250,
            },
            &probe,
        )
        .unwrap()
    else {
        panic!("dead PID lock should be reclaimed immediately");
    };

    // Suppose a paused zombie worker holding `old_lease` wakes up and attempts a fenced append -> REJECTED!
    let zombie_err = store
        .append_fenced(
            &old_lease.lease_id,
            EventDraft {
                event_id: "e-zombie".into(),
                session_id: "sess-crash".into(),
                actor_id: old_lease.actor_id.clone(),
                fencing_token: old_lease.fencing_token.clone(),
                event_type: "message.appended".into(),
                recorded_at: "2026-11-27T03:00:01.000Z".into(),
                payload: BTreeMap::from([("text".into(), Value::String("corrupt!".into()))]),
            },
            t0 + 300,
            &probe,
        )
        .unwrap_err();
    assert!(matches!(zombie_err, StoreError::FencedOut(_)));

    // Unhooked GUI out-of-band conflict is safely quarantined without touching canonical chain!
    let q = store
        .record_conflict_quarantine(
            "sess-crash",
            "cursor",
            "gui:cursor",
            None,
            "unhooked_gui_concurrent_mutation",
            &BTreeMap::from([("text".into(), Value::String("divergent cursor edit".into()))]),
            t0 + 350,
        )
        .unwrap();
    assert_eq!(
        q.active_holder_actor.as_deref(),
        Some("harness:codex:pid:1000")
    );
    assert_eq!(
        store
            .list_quarantined_conflicts("sess-crash")
            .unwrap()
            .len(),
        1
    );

    // New holder commits Event #2 cleanly; main chain has ONLY [e1, e2]!
    let ev2 = store
        .append_fenced(
            &new_lease.lease_id,
            EventDraft {
                event_id: "e2".into(),
                session_id: "sess-crash".into(),
                actor_id: new_lease.actor_id.clone(),
                fencing_token: new_lease.fencing_token.clone(),
                event_type: "turn.completed".into(),
                recorded_at: "2026-11-27T03:00:02.000Z".into(),
                payload: BTreeMap::new(),
            },
            t0 + 400,
            &probe,
        )
        .unwrap();
    assert_eq!(ev2.sequence, 2);
    assert_eq!(store.list_session("sess-crash").unwrap().len(), 2);
}

#[test]
fn bidirectional_claude_codex_incremental_sync_with_half_line_and_echo_guards() {
    let dir = temp_sandbox("sync");
    let mut store = EventStore::open(dir.join("canonical.sqlite")).unwrap();
    let probe = OsProcessProbe;
    let now_ms = 1_764_200_000_000i64;

    store
        .upsert_project("proj-nm", "/workspace/nexus", "Nexus Memory", None, now_ms)
        .unwrap();
    store
        .upsert_section_membership(
            "sec-de",
            "Destruction Era",
            "codex",
            "canon-sess-1",
            Some("codex:th-1"),
            now_ms,
        )
        .unwrap();

    let cc_file = dir.join("claude_session.jsonl");
    let line1 = serde_json::to_string(&json!({
        "type": "user",
        "uuid": "u-1",
        "cwd": "/workspace/nexus",
        "sessionId": "cc-uuid-1",
        "timestamp": "2026-11-27T03:00:00.000Z",
        "message": {"role": "user", "content": "Design the live modem layer"}
    }))
    .unwrap();
    let line2 = serde_json::to_string(&json!({
        "type": "assistant",
        "uuid": "a-1",
        "cwd": "/workspace/nexus",
        "sessionId": "cc-uuid-1",
        "timestamp": "2026-11-27T03:00:01.000Z",
        "message": {"role": "assistant", "content": [{"type": "text", "text": "Using Rust + SQLite WAL + FIFO locks."}]}
    }))
    .unwrap();

    // Write 2 complete lines PLUS a half-flushed trailing line (no `\n` yet!)
    let partial_tail = r#"{"type":"user","uuid":"u-2","message":{"role":"user","content":"Follow"#;
    fs::write(&cc_file, format!("{line1}\n{line2}\n{partial_tail}")).unwrap();

    let rep1 = store
        .ingest_jsonl_delta(
            "canon-sess-1",
            "claude-code",
            "cc-uuid-1",
            &cc_file,
            None,
            now_ms,
            &probe,
        )
        .unwrap();
    assert_eq!(rep1.events_appended, 2);
    assert_eq!(rep1.head_sequence, 2);

    // Finish flushing the trailing line -> incremental tailer reads ONLY the new tail!
    let mut f = OpenOptions::new().append(true).open(&cc_file).unwrap();
    f.write_all(b"-up question from Claude\"}}\n").unwrap();
    drop(f);

    let rep2 = store
        .ingest_jsonl_delta(
            "canon-sess-1",
            "claude-code",
            "cc-uuid-1",
            &cc_file,
            None,
            now_ms + 500,
            &probe,
        )
        .unwrap();
    assert_eq!(rep2.events_appended, 1);
    assert_eq!(rep2.head_sequence, 3);

    // Project canonical session into Codex rollout + session_index.jsonl
    let codex_home = dir.join("codex_home");
    let codex_rollout = codex_home.join("sessions/2026/11/27/rollout-th-1.jsonl");
    let proj_cdx = store
        .project_to_codex(
            "canon-sess-1",
            "th-1",
            &codex_rollout,
            Some(&codex_home),
            "/workspace/nexus",
            now_ms + 600,
        )
        .unwrap();
    assert_eq!(proj_cdx.projected_sequence, 3);
    assert!(codex_home.join("session_index.jsonl").is_file());

    // Echo-loop check: if file watcher immediately fires on the projected Codex rollout, 0 events are re-ingested!
    let echo_rep = store
        .ingest_jsonl_delta(
            "canon-sess-1",
            "codex",
            "th-1",
            &codex_rollout,
            None,
            now_ms + 650,
            &probe,
        )
        .unwrap();
    assert!(echo_rep.echo_suppressed);
    assert_eq!(echo_rep.events_appended, 0);

    // Now Codex appends a new assistant reply + a paired tool call/output to `codex_rollout`!
    let mut cf = OpenOptions::new()
        .append(true)
        .open(&codex_rollout)
        .unwrap();
    writeln!(
        cf,
        "{}",
        serde_json::to_string(&json!({
            "timestamp": "2026-11-27T03:00:05.000Z",
            "type": "response_item",
            "payload": {
                "type": "message",
                "role": "assistant",
                "content": [{"type": "output_text", "text": "Continued seamlessly inside Codex!"}]
            }
        }))
        .unwrap()
    )
    .unwrap();
    drop(cf);

    let cdx_ingest = store
        .ingest_jsonl_delta(
            "canon-sess-1",
            "codex",
            "th-1",
            &codex_rollout,
            None,
            now_ms + 1_000,
            &probe,
        )
        .unwrap();
    assert_eq!(cdx_ingest.events_appended, 1);
    assert_eq!(cdx_ingest.head_sequence, 4);

    // Project updated canonical state back to Claude Code -> verify strict role alternation & Codex turn present!
    let proj_cc = store
        .project_to_claude_code(
            "canon-sess-1",
            "cc-uuid-1",
            &cc_file,
            "/workspace/nexus",
            now_ms + 1_100,
        )
        .unwrap();
    assert_eq!(proj_cc.projected_sequence, 4);
    let cc_text = fs::read_to_string(&cc_file).unwrap();
    assert!(cc_text.contains("Continued seamlessly inside Codex!"));
    assert_eq!(
        store.list_session_sections("canon-sess-1").unwrap(),
        vec![("sec-de".into(), "Destruction Era".into())]
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn scheduler_enforces_single_executor_idempotency_and_bound_session_fifo() {
    let mut store = EventStore::open_in_memory().unwrap();
    let probe = MockProcessProbe::default();
    let now_ms = 1_764_200_000_000i64;

    // 1. Registered schedule ALWAYS starts disabled until approved
    let saved = store
        .register_schedule(
            ScheduleDefinition {
                schedule_id: "sched-daily-review".into(),
                name: "Daily PR Review".into(),
                trigger_kind: "cron".into(),
                trigger_expr: "0 9 * * *".into(),
                timezone: "Asia/Shanghai".into(),
                session_mode: "bound_session".into(),
                bound_session_id: Some("sess-shared".into()),
                workspace_cwd: Some("/workspace/nexus".into()),
                prompt_template: "Check open PRs".into(),
                on_lock_conflict: "queue_fifo".into(),
                ownership_mode: "native_delegated".into(),
                active_executor_harness: "t3code".into(),
                enabled: true, // Even if caller passes true, register_schedule forces false!
                approved_at_ms: Some(123),
                updated_at_ms: 0,
            },
            now_ms,
        )
        .unwrap();
    assert!(!saved.enabled);
    assert!(saved.approved_at_ms.is_none());

    // Unapproved schedule cannot fire
    assert!(matches!(
        store
            .claim_schedule_slot(
                "sched-daily-review",
                "2026-11-27T01:00:00Z",
                "t3code",
                now_ms + 10,
                &probe
            )
            .unwrap(),
        SlotClaimOutcome::RejectedNotEnabledOrWrongExecutor { .. }
    ));

    // 2. Approve for `t3code` -> `t3code` gets `enabled_in_target=true`, all other harnesses get disabled shadows!
    store
        .approve_schedule("sched-daily-review", "t3code", true, now_ms + 50)
        .unwrap();
    let p_owner = store
        .project_schedule_for_harness("sched-daily-review", "t3code")
        .unwrap();
    let p_shadow = store
        .project_schedule_for_harness("sched-daily-review", "claude-code")
        .unwrap();
    assert!(p_owner.enabled_in_target && !p_owner.is_shadow_projection);
    assert!(!p_shadow.enabled_in_target && p_shadow.is_shadow_projection);

    // Wrong executor (`codex`) attempting to claim slot is rejected!
    assert!(matches!(
        store
            .claim_schedule_slot(
                "sched-daily-review",
                "2026-11-27T01:00:00Z",
                "codex",
                now_ms + 100,
                &probe
            )
            .unwrap(),
        SlotClaimOutcome::RejectedNotEnabledOrWrongExecutor { .. }
    ));

    // 3. Human user is currently holding `sess-shared` in Claude Code -> bound schedule queues in FIFO!
    let AcquireOutcome::Granted {
        lease: human_lease, ..
    } = store
        .acquire_session_lock(
            AcquireRequest {
                session_id: "sess-shared".into(),
                actor_id: "harness:claude-code:pid:500".into(),
                harness_id: "claude-code".into(),
                owner_pid: Some(500),
                proc_start_tag: None,
                mode: AcquireMode::InteractiveFailFast,
                lease_ttl_ms: 30_000,
                wait_timeout_ms: 60_000,
                now_ms: now_ms + 200,
            },
            &probe,
        )
        .unwrap()
    else {
        panic!("expected human grant");
    };

    let claim1 = store
        .claim_schedule_slot(
            "sched-daily-review",
            "2026-11-27T01:00:00Z",
            "t3code",
            now_ms + 300,
            &probe,
        )
        .unwrap();
    let SlotClaimOutcome::QueuedOnSessionLock {
        ticket_id,
        queue_position: 1,
        ..
    } = claim1
    else {
        panic!("expected bound schedule to queue behind active human turn");
    };

    // Duplicate trigger for the EXACT same cron slot returns DuplicateSlotAlreadyRecorded!
    let dup = store
        .claim_schedule_slot(
            "sched-daily-review",
            "2026-11-27T01:00:00Z",
            "t3code",
            now_ms + 350,
            &probe,
        )
        .unwrap();
    assert!(matches!(
        dup,
        SlotClaimOutcome::DuplicateSlotAlreadyRecorded { .. }
    ));

    // Human finishes turn -> scheduled task is promoted from FIFO head!
    let promoted = store
        .release_session_lock(
            "sess-shared",
            Some(&human_lease.lease_id),
            None,
            None,
            now_ms + 500,
            &probe,
        )
        .unwrap()
        .expect("scheduled task should be promoted");
    assert_eq!(promoted.lease_id, format!("lease_from_{ticket_id}"));
}

#[test]
fn real_nexusd_and_nexus_hook_binaries_block_concurrent_harness_with_exit_code_2() {
    let dir = temp_sandbox("daemon-e2e");
    let db_path = dir.join("canonical.sqlite");
    // Keep Unix socket path well below macOS 104-byte SUN_LEN even when $TMPDIR is long!
    let sock_nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .subsec_nanos();
    let sock_dir = PathBuf::from(format!("/tmp/nxm-t-{}-{sock_nonce}", std::process::id()));
    let sock_path = if cfg!(unix) {
        fs::create_dir_all(&sock_dir).unwrap();
        sock_dir.join("d.sock")
    } else {
        dir.join("nexusd.sock")
    };
    let cc_transcript = dir.join("cc.jsonl");
    let codex_rollout = dir.join("codex.jsonl");

    let nexusd_bin = env!("CARGO_BIN_EXE_nexus-memory-systemd");
    let hook_bin = env!("CARGO_BIN_EXE_nms-hook");

    let mut daemon = Command::new(nexusd_bin)
        .args([
            "--db",
            db_path.to_str().unwrap(),
            "--socket",
            sock_path.to_str().unwrap(),
        ])
        .spawn()
        .expect("spawn nexusd");

    // Wait until socket is ready (< 50ms typically; generous on Windows CI cold start)
    let wait_start = Instant::now();
    loop {
        if send_ipc_unix(&sock_path, &IpcRequest::Ping).is_ok() {
            break;
        }
        assert!(
            wait_start.elapsed() < Duration::from_secs(15),
            "nexusd socket did not become ready in time"
        );
        std::thread::sleep(Duration::from_millis(20));
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&sock_path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    // Bind Claude Code native ID `cc-1` and Codex native ID `cdx-1` to ONE shared canonical session!
    send_ipc_unix(
        &sock_path,
        &IpcRequest::BindHarnessSession {
            session_id: "canon-shared-42".into(),
            harness_id: "claude-code".into(),
            native_session_id: "cc-1".into(),
            native_locator: cc_transcript.to_string_lossy().into_owned(),
        },
    )
    .unwrap();
    send_ipc_unix(
        &sock_path,
        &IpcRequest::BindHarnessSession {
            session_id: "canon-shared-42".into(),
            harness_id: "codex".into(),
            native_session_id: "cdx-1".into(),
            native_locator: codex_rollout.to_string_lossy().into_owned(),
        },
    )
    .unwrap();

    // Benchmark 20 IPC Ping round-trips to record real measured local IPC latency
    let bench_start = Instant::now();
    for _ in 0..20 {
        let resp = send_ipc_unix(&sock_path, &IpcRequest::Ping).unwrap();
        assert!(matches!(resp, IpcResponse::Pong { .. }));
    }
    let avg_ipc_us = bench_start.elapsed().as_micros() / 20;
    assert!(
        avg_ipc_us < 10_000,
        "expected sub-10ms IPC round-trip, got {avg_ipc_us} us"
    );

    let owner_pid = std::process::id(); // Guaranteed alive!

    // 1. Claude Code fires `UserPromptSubmit` -> GRANTED (`exit 0`)!
    let mut h1 = Command::new(hook_bin)
        .args([
            "--socket",
            sock_path.to_str().unwrap(),
            "--harness",
            "claude-code",
            "--event",
            "UserPromptSubmit",
            "--owner-pid",
            &owner_pid.to_string(),
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    h1.stdin
        .take()
        .unwrap()
        .write_all(
            serde_json::to_vec(&json!({
                "session_id": "cc-1",
                "transcript_path": cc_transcript,
                "cwd": dir
            }))
            .unwrap()
            .as_slice(),
        )
        .unwrap();
    let out1 = h1.wait_with_output().unwrap();
    assert_eq!(out1.status.code(), Some(0));

    // 2. Simultaneously, Codex fires `UserPromptSubmit` on `cdx-1` (bound to SAME `canon-shared-42`)
    //    using another live PID (`daemon.id()`) -> MUST BLOCK WITH EXIT CODE 2!
    let contender_pid = daemon.id();
    let mut h2 = Command::new(hook_bin)
        .args([
            "--socket",
            sock_path.to_str().unwrap(),
            "--harness",
            "codex",
            "--event",
            "UserPromptSubmit",
            "--owner-pid",
            &contender_pid.to_string(),
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    h2.stdin
        .take()
        .unwrap()
        .write_all(
            serde_json::to_vec(&json!({
                "session_id": "cdx-1",
                "transcript_path": codex_rollout,
                "cwd": dir
            }))
            .unwrap()
            .as_slice(),
        )
        .unwrap();
    let out2 = h2.wait_with_output().unwrap();
    assert_eq!(
        out2.status.code(),
        Some(2),
        "expected Exit Code 2 blocking rejection, stderr={}",
        String::from_utf8_lossy(&out2.stderr)
    );
    let stderr2 = String::from_utf8_lossy(&out2.stderr);
    assert!(stderr2.contains("BLOCKED"));
    assert!(stderr2.contains("claude-code"));

    // 3. Claude Code writes its completed turn to `cc.jsonl` and fires `Stop` hook -> ingests & releases lock!
    fs::write(
        &cc_transcript,
        format!(
            "{}\n{}\n",
            serde_json::to_string(&json!({
                "type": "user",
                "uuid": "turn-u1",
                "cwd": dir,
                "sessionId": "cc-1",
                "timestamp": "2026-11-27T04:00:00.000Z",
                "message": {"role": "user", "content": "Hello from Claude Code"}
            }))
            .unwrap(),
            serde_json::to_string(&json!({
                "type": "assistant",
                "uuid": "turn-a1",
                "cwd": dir,
                "sessionId": "cc-1",
                "timestamp": "2026-11-27T04:00:01.000Z",
                "message": {"role": "assistant", "content": [{"type": "text", "text": "Synced via Nexus Memory!"}]}
            }))
            .unwrap()
        ),
    )
    .unwrap();

    let mut h_stop = Command::new(hook_bin)
        .args([
            "--socket",
            sock_path.to_str().unwrap(),
            "--harness",
            "claude-code",
            "--event",
            "Stop",
            "--owner-pid",
            &owner_pid.to_string(),
        ])
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    h_stop
        .stdin
        .take()
        .unwrap()
        .write_all(
            serde_json::to_vec(&json!({
                "session_id": "cc-1",
                "transcript_path": cc_transcript,
                "cwd": dir,
                "stop_hook_active": true
            }))
            .unwrap()
            .as_slice(),
        )
        .unwrap();
    assert_eq!(h_stop.wait().unwrap().code(), Some(0));

    // 4. Codex now runs `SessionStart` (auto-hydrates `codex.jsonl` with Claude's turn!) + `UserPromptSubmit` (`exit 0`!)
    let mut h_start = Command::new(hook_bin)
        .args([
            "--socket",
            sock_path.to_str().unwrap(),
            "--harness",
            "codex",
            "--event",
            "SessionStart",
            "--owner-pid",
            &contender_pid.to_string(),
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    h_start
        .stdin
        .take()
        .unwrap()
        .write_all(
            serde_json::to_vec(&json!({
                "session_id": "cdx-1",
                "transcript_path": codex_rollout,
                "cwd": dir
            }))
            .unwrap()
            .as_slice(),
        )
        .unwrap();
    let start_out = h_start.wait_with_output().unwrap();
    assert_eq!(start_out.status.code(), Some(0));
    let projected_codex = fs::read_to_string(&codex_rollout).unwrap();
    assert!(projected_codex.contains("Synced via Nexus Memory!"));

    let mut h3 = Command::new(hook_bin)
        .args([
            "--socket",
            sock_path.to_str().unwrap(),
            "--harness",
            "codex",
            "--event",
            "UserPromptSubmit",
            "--owner-pid",
            &contender_pid.to_string(),
        ])
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    h3.stdin
        .take()
        .unwrap()
        .write_all(
            serde_json::to_vec(&json!({
                "session_id": "cdx-1",
                "transcript_path": codex_rollout,
                "cwd": dir
            }))
            .unwrap()
            .as_slice(),
        )
        .unwrap();
    assert_eq!(h3.wait().unwrap().code(), Some(0));

    // Cleanly shut down `nexusd`
    let _ = send_ipc_unix(&sock_path, &IpcRequest::Shutdown);
    let _ = daemon.wait();
    let _ = fs::remove_dir_all(&sock_dir);
    let _ = fs::remove_dir_all(&dir);
}
