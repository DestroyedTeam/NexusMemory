//! ACP (Agent Client Protocol) JSON-RPC 2.0 Pre-Execution Session Lock Proxy (`nexus-acp-proxy`).
//!
//! Mediates stdio JSON-RPC frames for ACP-native Harnesses (Zed External Agents, Kiro, OpenCode ACP, Goose):
//! - Intercepts `session/prompt` BEFORE forwarding to the downstream agent subprocess;
//! - Resolves canonical `session_id` and acquires an exclusive FIFO lease on `nexusd`;
//! - On lock contention, immediately synthesizes a JSON-RPC error (`-32001`) with holder provenance
//!   so ZERO LLM tokens or tool side effects occur;
//! - Releases the lease cleanly when the matching JSON-RPC response arrives from the agent.

use crate::coordinator::{AcquireMode, AcquireOutcome};
use crate::ipc::{send_ipc_unix, IpcRequest, IpcResponse};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::Path;

pub const ACP_ERR_SESSION_LOCKED: i64 = -32001;

#[derive(Debug, Default)]
pub struct AcpProxyState {
    inflight_leases: HashMap<String, (String, String)>, // rpc_id_key -> (canonical_session_id, lease_id)
}

#[derive(Debug, Clone, PartialEq)]
pub enum AcpClientAction {
    Forward(String),
    RejectToClient(String),
}

fn rpc_id_key(id: &Value) -> String {
    match id {
        Value::String(s) => format!("s:{s}"),
        Value::Number(n) => format!("n:{n}"),
        other => other.to_string(),
    }
}

impl AcpProxyState {
    pub fn inflight_count(&self) -> usize {
        self.inflight_leases.len()
    }

    /// Inspect one client->agent JSON-RPC line; gate `session/prompt` against `nexusd` FIFO lock!
    pub fn handle_client_frame(
        &mut self,
        raw_line: &str,
        socket_path: &Path,
        harness_id: &str,
        owner_pid: u32,
    ) -> AcpClientAction {
        let Ok(val) = serde_json::from_str::<Value>(raw_line.trim()) else {
            return AcpClientAction::Forward(raw_line.to_string());
        };
        let method = val.get("method").and_then(Value::as_str).unwrap_or("");
        if matches!(method, "session/load" | "session/resume") {
            // Proactively catch up native session file from canonical store BEFORE downstream agent loads it!
            if let Some(native_sid) = val
                .get("params")
                .and_then(|p| p.get("sessionId").or_else(|| p.get("session_id")))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let cwd = val
                    .get("params")
                    .and_then(|p| p.get("cwd"))
                    .and_then(Value::as_str)
                    .map(ToString::to_string);
                let _ = send_ipc_unix(
                    socket_path,
                    &IpcRequest::SyncIfStale {
                        harness_id: harness_id.into(),
                        native_session_id: native_sid.into(),
                        transcript_path: None,
                        cwd,
                    },
                );
            }
            return AcpClientAction::Forward(raw_line.to_string());
        }
        if method != "session/prompt" {
            return AcpClientAction::Forward(raw_line.to_string());
        }

        let native_sid = val
            .get("params")
            .and_then(|p| p.get("sessionId").or_else(|| p.get("session_id")))
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if native_sid.is_empty() {
            return AcpClientAction::Forward(raw_line.to_string());
        }

        let canonical_sid = match send_ipc_unix(
            socket_path,
            &IpcRequest::ResolveSession {
                harness_id: harness_id.into(),
                native_session_id: native_sid.into(),
            },
        ) {
            Ok(IpcResponse::SessionResolved {
                canonical_session_id,
                ..
            }) => canonical_session_id,
            _ => native_sid.to_string(),
        };

        let actor_id = format!("acp:{harness_id}:pid:{owner_pid}");
        match send_ipc_unix(
            socket_path,
            &IpcRequest::AcquireLock {
                session_id: canonical_sid.clone(),
                actor_id,
                harness_id: harness_id.into(),
                owner_pid: Some(owner_pid),
                proc_start_tag: None,
                mode: AcquireMode::InteractiveFailFast,
                lease_ttl_ms: None,
            },
        ) {
            Ok(IpcResponse::AcquireResult {
                outcome: AcquireOutcome::Granted { lease, .. },
            }) => {
                if let Some(id_val) = val.get("id") {
                    self.inflight_leases
                        .insert(rpc_id_key(id_val), (lease.session_id, lease.lease_id));
                }
                AcpClientAction::Forward(raw_line.to_string())
            }
            Ok(IpcResponse::AcquireResult {
                outcome:
                    AcquireOutcome::RejectedLocked {
                        holder,
                        queued_waiters,
                    },
            }) => {
                let err_resp = json!({
                    "jsonrpc": "2.0",
                    "id": val.get("id").cloned().unwrap_or(Value::Null),
                    "error": {
                        "code": ACP_ERR_SESSION_LOCKED,
                        "message": format!(
                            "[Nexus Memory] ACP BLOCKED: Session '{}' is exclusively write-locked by '{}' (actor={}, pid={:?}, fencing_token={}, queued_waiters={}).",
                            canonical_sid,
                            holder.harness_id,
                            holder.actor_id,
                            holder.owner_pid,
                            holder.fencing_token,
                            queued_waiters
                        ),
                        "data": {
                            "canonical_session_id": canonical_sid,
                            "holder_harness": holder.harness_id,
                            "holder_actor": holder.actor_id,
                            "fencing_token": holder.fencing_token
                        }
                    }
                });
                AcpClientAction::RejectToClient(serde_json::to_string(&err_resp).unwrap())
            }
            _ => AcpClientAction::Forward(raw_line.to_string()),
        }
    }

    /// Inspect one agent->client JSON-RPC response line; release matching FIFO lock on turn completion!
    pub fn handle_agent_frame(&mut self, raw_line: &str, socket_path: &Path) -> Option<String> {
        let Ok(val) = serde_json::from_str::<Value>(raw_line.trim()) else {
            return None;
        };
        let has_terminal = val.get("result").is_some() || val.get("error").is_some();
        if !has_terminal {
            return None;
        }
        let id_val = val.get("id")?;
        let key = rpc_id_key(id_val);
        let (session_id, lease_id) = self.inflight_leases.remove(&key)?;
        let _ = send_ipc_unix(
            socket_path,
            &IpcRequest::ReleaseLock {
                session_id: session_id.clone(),
                lease_id: Some(lease_id),
                actor_id: None,
                owner_pid: None,
            },
        );
        Some(session_id)
    }

    /// Release all remaining in-flight leases when the downstream agent exits or crashes.
    pub fn release_all_inflight(&mut self, socket_path: &Path) {
        for (_, (session_id, lease_id)) in self.inflight_leases.drain() {
            let _ = send_ipc_unix(
                socket_path,
                &IpcRequest::ReleaseLock {
                    session_id,
                    lease_id: Some(lease_id),
                    actor_id: None,
                    owner_pid: None,
                },
            );
        }
    }
}
