//! `nms-hook` — Sub-millisecond Pre-LLM / Pre-Tool Lifecycle Hook Gate for AI Harnesses.
//!
//! Exit code contract (compatible with Claude Code & Codex lifecycle hooks):
//! - `0`: Action allowed (or non-blocking lifecycle sync on `SessionStart` / `Stop`).
//! - `2`: **BLOCKING REJECTION** on `UserPromptSubmit` / `PreToolUse` when the target canonical
//!   session is exclusively write-locked by another Harness/process! `stderr` carries the
//!   exact lock holder provenance so ZERO LLM tokens or tool side effects occur.

use nexus_memory_system_core::coordinator::{AcquireMode, AcquireOutcome};
use nexus_memory_system_core::ipc::{default_socket_path, send_ipc_unix, IpcRequest, IpcResponse};
use serde_json::Value;
use std::io::Read;
use std::path::PathBuf;
use std::process::ExitCode;

fn parent_or_override_pid(cli_pid: Option<u32>) -> u32 {
    if let Some(p) = cli_pid {
        return p;
    }
    for key in ["NMS_OWNER_PID", "NEXUS_MEMORY_OWNER_PID"] {
        if let Ok(env_pid) = std::env::var(key) {
            if let Ok(parsed) = env_pid.parse::<u32>() {
                return parsed;
            }
        }
    }
    #[cfg(unix)]
    {
        // SAFETY: `getppid` is async-signal-safe and returns the parent Harness PID!
        unsafe { libc::getppid() as u32 }
    }
    #[cfg(not(unix))]
    {
        std::process::id()
    }
}

fn main() -> ExitCode {
    let mut socket_path: Option<PathBuf> = None;
    let mut harness_id = String::from("claude-code");
    let mut event_override: Option<String> = None;
    let mut owner_pid_arg: Option<u32> = None;

    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--socket" => socket_path = args.next().map(PathBuf::from),
            "--harness" => {
                if let Some(h) = args.next() {
                    harness_id = h;
                }
            }
            "--event" => event_override = args.next(),
            "--owner-pid" => owner_pid_arg = args.next().and_then(|v| v.parse::<u32>().ok()),
            "--version" | "-V" => {
                println!("nms-hook {}", env!("CARGO_PKG_VERSION"));
                return ExitCode::SUCCESS;
            }
            "--help" | "-h" => {
                println!(
                    "Usage: nms-hook [--socket <sock>] --harness <id> [--event <SessionStart|UserPromptSubmit|PreToolUse|Stop>] [--owner-pid <pid>]"
                );
                return ExitCode::SUCCESS;
            }
            _ => {}
        }
    }

    let mut stdin_buf = String::new();
    let _ = std::io::stdin().read_to_string(&mut stdin_buf);
    let payload: Value = if stdin_buf.trim().is_empty() {
        Value::Object(Default::default())
    } else {
        match serde_json::from_str(&stdin_buf) {
            Ok(v) => v,
            Err(_) => Value::Object(Default::default()),
        }
    };

    let hook_event = event_override
        .or_else(|| {
            payload
                .get("hook_event_name")
                .and_then(Value::as_str)
                .map(ToString::to_string)
        })
        .unwrap_or_else(|| "UserPromptSubmit".into());

    let native_session_id = payload
        .get("session_id")
        .or_else(|| payload.get("sessionId"))
        .or_else(|| payload.get("thread_id"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();

    if native_session_id.is_empty() {
        // Nothing to lock without a session identifier; fail open cleanly.
        return ExitCode::SUCCESS;
    }

    let transcript_path = payload
        .get("transcript_path")
        .or_else(|| payload.get("rollout_path"))
        .and_then(Value::as_str)
        .map(ToString::to_string);
    let cwd = payload
        .get("cwd")
        .and_then(Value::as_str)
        .map(ToString::to_string);

    let sock = socket_path.unwrap_or_else(default_socket_path);
    let owner_pid = parent_or_override_pid(owner_pid_arg);
    let actor_id = format!("harness:{harness_id}:pid:{owner_pid}");

    // Resolve canonical session_id if bound in Nexus Memory (falls back to native_session_id)
    let (canonical_session_id, already_bound) = match send_ipc_unix(
        &sock,
        &IpcRequest::ResolveSession {
            harness_id: harness_id.clone(),
            native_session_id: native_session_id.clone(),
        },
    ) {
        Ok(IpcResponse::SessionResolved {
            canonical_session_id,
            head_sequence,
            ..
        }) => {
            let bound = head_sequence > 0 || canonical_session_id != native_session_id;
            (canonical_session_id, bound)
        }
        Ok(_) => (native_session_id.clone(), false),
        Err(err) => {
            // If daemon is unreachable, log non-blocking warning (Exit 1 != Exit 2 in Claude Code)
            eprintln!(
                "[Nexus Memory System] warning: nexus-memory-systemd unreachable at {}: {err}",
                sock.display()
            );
            return ExitCode::SUCCESS;
        }
    };

    let normalized_event = match hook_event.as_str() {
        "BeforeAgent" | "BeforeModel" => "UserPromptSubmit",
        "BeforeTool" => "PreToolUse",
        "AfterAgent" | "SessionEnd" => "Stop",
        other => other,
    };

    match normalized_event {
        "SessionStart" => {
            if let Ok(IpcResponse::SyncedStatus {
                canonical_session_id,
                updated: true,
                projected_sequence,
            }) = send_ipc_unix(
                &sock,
                &IpcRequest::SyncIfStale {
                    harness_id: harness_id.clone(),
                    native_session_id,
                    transcript_path,
                    cwd,
                },
            ) {
                println!(
                    "[Nexus Memory System] Synchronized session {canonical_session_id} to canonical sequence #{projected_sequence}."
                );
            }
            ExitCode::SUCCESS
        }
        "UserPromptSubmit" | "PreToolUse" => {
            // Runtime Workspace Root Guard runs on turn submit (`UserPromptSubmit`); skip redundant
            // per-tool workspace IPC round-trips on `PreToolUse` so multi-file edits stay fast.
            if normalized_event == "UserPromptSubmit" {
                if let Some(ref incoming_cwd) = cwd {
                    if !incoming_cwd.trim().is_empty() {
                        if let Ok(IpcResponse::WorkspaceGuardChecked { result }) = send_ipc_unix(
                            &sock,
                            &IpcRequest::CheckWorkspaceGuard {
                                session_id: canonical_session_id.clone(),
                                cwd: incoming_cwd.clone(),
                            },
                        ) {
                            if !result.allowed {
                                let reason = result
                                    .reason
                                    .unwrap_or_else(|| "workspace root mismatch".into());
                                let strict = [
                                    "NMS_STRICT_WORKSPACE_GUARD",
                                    "NEXUS_MEMORY_STRICT_WORKSPACE_GUARD",
                                ]
                                .iter()
                                .any(|k| {
                                    std::env::var(k)
                                        .map(|v| matches!(v.trim(), "1" | "true" | "yes"))
                                        .unwrap_or(false)
                                });
                                let msg = format!(
                                    "[Nexus Memory System] WORKSPACE GUARD ({hook_event}): {reason}"
                                );
                                eprintln!("{msg}");
                                if strict {
                                    if matches!(harness_id.as_str(), "gemini-cli" | "gemini") {
                                        println!(
                                            "{}",
                                            serde_json::json!({"decision": "deny", "reason": msg})
                                        );
                                    }
                                    return ExitCode::from(2);
                                }
                            }
                        }
                    }
                }
            }
            match send_ipc_unix(
                &sock,
                &IpcRequest::AcquireLock {
                    session_id: canonical_session_id.clone(),
                    actor_id: actor_id.clone(),
                    harness_id: harness_id.clone(),
                    owner_pid: Some(owner_pid),
                    proc_start_tag: None,
                    mode: AcquireMode::InteractiveFailFast,
                    lease_ttl_ms: None,
                },
            ) {
                Ok(IpcResponse::AcquireResult {
                    outcome: AcquireOutcome::Granted { lease, .. },
                }) => {
                    // Auto-register transcript path binding on `UserPromptSubmit` or first unbound `PreToolUse`
                    if normalized_event == "UserPromptSubmit" || !already_bound {
                        if let Some(tp) = transcript_path {
                            if !tp.is_empty() {
                                let _ = send_ipc_unix(
                                    &sock,
                                    &IpcRequest::BindHarnessSession {
                                        session_id: lease.session_id.clone(),
                                        harness_id: harness_id.clone(),
                                        native_session_id,
                                        native_locator: tp,
                                    },
                                );
                            }
                        }
                    }
                    // Warm-process live hot-sync: if this exact persistent process (e.g. warm
                    // T3 Code Claude Agent SDK worker or interactive Claude REPL) previously ran
                    // on this session and OTHER Harnesses appended canonical turns since then,
                    // inject ONLY those delta turns via Claude's official `additionalContext`!
                    // Cold `--resume` launches & normal single-harness turns emit ZERO tokens.
                    if normalized_event == "UserPromptSubmit" {
                        if let Ok(IpcResponse::WarmDeltaContext {
                            delta_context: Some(delta),
                            ..
                        }) = send_ipc_unix(
                            &sock,
                            &IpcRequest::WarmDeltaSync {
                                session_id: lease.session_id,
                                actor_id,
                                record_only: false,
                            },
                        ) {
                            println!(
                                "{}",
                                serde_json::json!({
                                    "hookSpecificOutput": {
                                        "hookEventName": "UserPromptSubmit",
                                        "additionalContext": delta
                                    }
                                })
                            );
                        }
                    }
                    ExitCode::SUCCESS
                }
                Ok(IpcResponse::AcquireResult {
                    outcome:
                        AcquireOutcome::RejectedLocked {
                            holder,
                            queued_waiters,
                        },
                }) => {
                    let msg = format!(
                        "[Nexus Memory System] BLOCKED ({hook_event}): Session '{}' is exclusively write-locked by '{}' (actor={}, pid={:?}, fencing_token={}, queued_waiters={}). Wait for the active turn to finish, view read-only, or fork a child session.",
                        canonical_session_id,
                        holder.harness_id,
                        holder.actor_id,
                        holder.owner_pid,
                        holder.fencing_token,
                        queued_waiters
                    );
                    eprintln!("{msg}");
                    if matches!(harness_id.as_str(), "gemini-cli" | "gemini") {
                        println!("{}", serde_json::json!({"decision": "deny", "reason": msg}));
                    }
                    // Exit code 2 instructs Claude Code, Codex, Antigravity & Gemini CLI hooks to BLOCK immediately!
                    ExitCode::from(2)
                }
                Ok(IpcResponse::Error { code, message }) => {
                    eprintln!("[Nexus Memory System] coordinator error ({code}): {message}");
                    ExitCode::SUCCESS
                }
                _ => ExitCode::SUCCESS,
            }
        }
        "Stop" => {
            // Never return Exit 2 on `Stop` (Exit 2 on Stop forces infinite continuation!).
            // Inspect active locks first:
            // - If WE hold the lease, ingest strictly under that `lease_id` (zero extra fencing bump)
            //   and release our own lease cleanly.
            // - If a FOREIGN harness/actor holds the lock (e.g. our old lock was force-unlocked),
            //   refuse to clobber or unlock the foreign holder!
            let mut own_lease_id: Option<String> = None;
            let mut foreign_holder: Option<String> = None;
            if let Ok(IpcResponse::ActiveLocks { locks }) =
                send_ipc_unix(&sock, &IpcRequest::ListLocks)
            {
                if let Some(active) = locks
                    .into_iter()
                    .find(|l| l.session_id == canonical_session_id)
                {
                    let is_ours = active.actor_id == actor_id
                        || (active.harness_id == harness_id && active.owner_pid == Some(owner_pid));
                    if is_ours {
                        own_lease_id = Some(active.lease_id);
                    } else {
                        foreign_holder =
                            Some(format!("{} ({})", active.harness_id, active.actor_id));
                    }
                }
            }

            if let Some(holder) = foreign_holder {
                eprintln!(
                    "[Nexus Memory System] Stop hook skipped unguarded ingest for '{}' (exclusively locked by {holder}).",
                    canonical_session_id
                );
                return ExitCode::SUCCESS;
            }

            if let Some(tp) = transcript_path {
                if std::path::Path::new(&tp).is_file() {
                    let _ = send_ipc_unix(
                        &sock,
                        &IpcRequest::IngestJsonl {
                            session_id: canonical_session_id.clone(),
                            harness_id: harness_id.clone(),
                            native_session_id,
                            path: tp,
                            lease_id: own_lease_id.clone(),
                        },
                    );
                }
            }
            // Record this warm process's post-turn canonical watermark so its OWN turns are
            // never re-injected back into itself on the next prompt!
            let _ = send_ipc_unix(
                &sock,
                &IpcRequest::WarmDeltaSync {
                    session_id: canonical_session_id.clone(),
                    actor_id: actor_id.clone(),
                    record_only: true,
                },
            );
            let _ = send_ipc_unix(
                &sock,
                &IpcRequest::ReleaseLock {
                    session_id: canonical_session_id,
                    lease_id: own_lease_id,
                    actor_id: Some(actor_id),
                    owner_pid: Some(owner_pid),
                },
            );
            ExitCode::SUCCESS
        }
        _ => ExitCode::SUCCESS,
    }
}
