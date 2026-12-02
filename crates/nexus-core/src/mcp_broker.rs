//! `nexus-mcp-broker` — Local Multi-Harness MCP Process-Pool Multiplexer.
//!
//! Eliminates N×M duplicate MCP subprocess RAM bloat across concurrent AI Harnesses:
//! - Spawns at most **one** shared upstream stdio MCP server subprocess per `(server_name, scope, project_id)`
//! - Resolves `${ENV_VAR}` secrets strictly in process memory from `SecretVault` (zero disk/SQLite leaks)
//! - Caches `initialize` capabilities so subsequent Harnesses attach cleanly without resetting upstream state
//! - Rewrites JSON-RPC 2.0 `id`s deterministically and serializes per-upstream stdio framing (different
//!   upstream servers execute in full parallel; zero cross-client response leakage!)
//! - Automatically restarts crashed upstream servers and reaps idle processes cleanly on shutdown.

use crate::resources::McpRegistryEntry;
use crate::store::{EventStore, StoreError};
use crate::time_util::now_epoch_ms;
use crate::vault::{resolve_mcp_env_template, SecretVault};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
#[cfg(unix)]
use std::sync::atomic::AtomicBool;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
#[cfg(unix)]
use std::thread;

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct PoolKey {
    pub server_name: String,
    pub scope: String,
    pub project_id: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpBrokerStats {
    pub active_upstreams: usize,
    pub upstream_pids: HashMap<String, u32>,
    pub total_spawns: u64,
    pub crash_restarts: u64,
    pub multiplexed_requests: u64,
    pub cached_initializes: u64,
    pub saved_process_spawns: u64,
}

struct UpstreamServer {
    entry: McpRegistryEntry,
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    cached_initialize_result: Option<Value>,
    last_used_ms: i64,
    next_internal_id: u64,
}

impl UpstreamServer {
    fn spawn(entry: McpRegistryEntry, vault: &dyn SecretVault) -> Result<Self, StoreError> {
        let Some(ref program) = entry.command else {
            return Err(StoreError::State(format!(
                "MCP server '{}' has no stdio command (URL-only servers do not need subprocess pooling)",
                entry.server_name
            )));
        };
        let resolved = resolve_mcp_env_template(&entry.env_template, vault)?;
        let mut cmd = Command::new(program);
        cmd.args(&entry.args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        for (k, v) in &resolved.env {
            cmd.env(k, v);
        }
        let mut child = cmd.spawn().map_err(|e| {
            StoreError::State(format!(
                "failed to spawn upstream MCP server '{}' ({program}): {e}",
                entry.server_name
            ))
        })?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| StoreError::State("upstream MCP stdin unavailable".into()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| StoreError::State("upstream MCP stdout unavailable".into()))?;
        Ok(Self {
            entry,
            child,
            stdin,
            stdout: BufReader::new(stdout),
            cached_initialize_result: None,
            last_used_ms: now_epoch_ms(),
            next_internal_id: 1,
        })
    }

    fn is_alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    fn pid(&self) -> u32 {
        self.child.id()
    }

    fn call_jsonrpc(&mut self, req: &Value) -> Result<Option<Value>, StoreError> {
        self.last_used_ms = now_epoch_ms();
        let method = req.get("method").and_then(Value::as_str).unwrap_or("");
        let orig_id = req.get("id").cloned();

        // Notifications (no `id`): suppress duplicate `notifications/initialized` once initialized!
        if orig_id.is_none() {
            if method == "notifications/initialized" && self.cached_initialize_result.is_some() {
                return Ok(None);
            }
            let encoded = serde_json::to_string(req)
                .map_err(|e| StoreError::State(format!("serialize MCP notification: {e}")))?;
            writeln!(self.stdin, "{encoded}")?;
            self.stdin.flush()?;
            return Ok(None);
        }

        // Cached `initialize` replay for subsequent Harnesses sharing the same upstream process!
        if method == "initialize" {
            if let Some(ref cached) = self.cached_initialize_result {
                return Ok(Some(json!({
                    "jsonrpc": "2.0",
                    "id": orig_id.unwrap_or(Value::Null),
                    "result": cached
                })));
            }
        }

        let internal_id = self.next_internal_id;
        self.next_internal_id = self.next_internal_id.wrapping_add(1);

        let mut forwarded = req.clone();
        if let Some(obj) = forwarded.as_object_mut() {
            obj.insert("id".into(), Value::Number(internal_id.into()));
        }
        let encoded = serde_json::to_string(&forwarded)
            .map_err(|e| StoreError::State(format!("serialize MCP request: {e}")))?;
        writeln!(self.stdin, "{encoded}")?;
        self.stdin.flush()?;

        // Read lines until the matching `internal_id` response returns (skip server notifications).
        loop {
            let mut line = String::new();
            let n = self.stdout.read_line(&mut line)?;
            if n == 0 {
                return Err(StoreError::State(format!(
                    "upstream MCP server '{}' closed stdout unexpectedly (EOF)",
                    self.entry.server_name
                )));
            }
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Ok(mut resp) = serde_json::from_str::<Value>(trimmed) else {
                continue;
            };
            if resp.get("id").and_then(Value::as_u64) == Some(internal_id) {
                if method == "initialize" {
                    if let Some(res) = resp.get("result").cloned() {
                        self.cached_initialize_result = Some(res);
                    }
                }
                if let Some(obj) = resp.as_object_mut() {
                    obj.insert("id".into(), orig_id.unwrap_or(Value::Null));
                }
                return Ok(Some(resp));
            }
        }
    }
}

impl Drop for UpstreamServer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Thread-safe shared pool of live upstream stdio MCP server subprocesses.
pub struct McpBrokerPool {
    db_path: std::path::PathBuf,
    vault: Arc<dyn SecretVault>,
    servers: Mutex<HashMap<PoolKey, Arc<Mutex<UpstreamServer>>>>,
    total_spawns: AtomicU64,
    crash_restarts: AtomicU64,
    multiplexed_requests: AtomicU64,
    cached_initializes: AtomicU64,
    saved_process_spawns: AtomicU64,
}

impl McpBrokerPool {
    pub fn new(db_path: impl Into<std::path::PathBuf>, vault: Arc<dyn SecretVault>) -> Self {
        Self {
            db_path: db_path.into(),
            vault,
            servers: Mutex::new(HashMap::new()),
            total_spawns: AtomicU64::new(0),
            crash_restarts: AtomicU64::new(0),
            multiplexed_requests: AtomicU64::new(0),
            cached_initializes: AtomicU64::new(0),
            saved_process_spawns: AtomicU64::new(0),
        }
    }

    fn lookup_entry(&self, key: &PoolKey) -> Result<McpRegistryEntry, StoreError> {
        let store = EventStore::open(&self.db_path)?;
        let list = store.list_mcp_servers(Some(&key.scope), Some(&key.project_id))?;
        if let Some(e) = list.into_iter().find(|m| m.server_name == key.server_name) {
            return Ok(e);
        }
        // Fallback: search across all scopes/projects if caller omitted exact scope
        let all = store.list_mcp_servers(None, None)?;
        all.into_iter()
            .find(|m| m.server_name == key.server_name)
            .ok_or_else(|| {
                StoreError::NotFound(format!(
                    "MCP server '{}' not registered in canonical store",
                    key.server_name
                ))
            })
    }

    fn get_or_spawn(&self, key: &PoolKey) -> Result<Arc<Mutex<UpstreamServer>>, StoreError> {
        let mut map = self.servers.lock().unwrap();
        if let Some(existing) = map.get(key) {
            let mut srv = existing.lock().unwrap();
            if srv.is_alive() {
                self.saved_process_spawns.fetch_add(1, Ordering::Relaxed);
                return Ok(Arc::clone(existing));
            }
            drop(srv);
            map.remove(key);
            self.crash_restarts.fetch_add(1, Ordering::Relaxed);
        }
        let entry = self.lookup_entry(key)?;
        let spawned = UpstreamServer::spawn(entry, self.vault.as_ref())?;
        self.total_spawns.fetch_add(1, Ordering::Relaxed);
        let handle = Arc::new(Mutex::new(spawned));
        map.insert(key.clone(), Arc::clone(&handle));
        Ok(handle)
    }

    /// Forward one JSON-RPC 2.0 frame to the pooled upstream MCP server, automatically recovering
    /// once if the upstream process crashed mid-call!
    pub fn forward_rpc(&self, key: &PoolKey, req: &Value) -> Result<Option<Value>, StoreError> {
        let method = req.get("method").and_then(Value::as_str).unwrap_or("");
        self.multiplexed_requests.fetch_add(1, Ordering::Relaxed);

        let handle = self.get_or_spawn(key)?;
        let was_cached_init = {
            let srv = handle.lock().unwrap();
            method == "initialize" && srv.cached_initialize_result.is_some()
        };
        let first_attempt = {
            let mut srv = handle.lock().unwrap();
            srv.call_jsonrpc(req)
        };

        match first_attempt {
            Ok(resp) => {
                if was_cached_init {
                    self.cached_initializes.fetch_add(1, Ordering::Relaxed);
                }
                Ok(resp)
            }
            Err(_) => {
                // Upstream process crashed mid-request -> evict, respawn cleanly, and retry once!
                {
                    let mut map = self.servers.lock().unwrap();
                    map.remove(key);
                }
                self.crash_restarts.fetch_add(1, Ordering::Relaxed);
                let fresh = self.get_or_spawn(key)?;
                let mut srv = fresh.lock().unwrap();
                srv.call_jsonrpc(req)
            }
        }
    }

    /// Reap upstream MCP processes idle longer than `max_idle_ms`.
    pub fn evict_idle(&self, max_idle_ms: i64) -> usize {
        let now = now_epoch_ms();
        let mut map = self.servers.lock().unwrap();
        let stale: Vec<PoolKey> = map
            .iter()
            .filter_map(|(k, v)| {
                let mut srv = v.lock().unwrap();
                if !srv.is_alive() || now.saturating_sub(srv.last_used_ms) >= max_idle_ms {
                    Some(k.clone())
                } else {
                    None
                }
            })
            .collect();
        let count = stale.len();
        for k in stale {
            map.remove(&k);
        }
        count
    }

    pub fn stats(&self) -> McpBrokerStats {
        let map = self.servers.lock().unwrap();
        let mut upstream_pids = HashMap::new();
        for (k, v) in map.iter() {
            let mut srv = v.lock().unwrap();
            if srv.is_alive() {
                upstream_pids.insert(
                    format!("{}:{}:{}", k.scope, k.project_id, k.server_name),
                    srv.pid(),
                );
            }
        }
        McpBrokerStats {
            active_upstreams: upstream_pids.len(),
            upstream_pids,
            total_spawns: self.total_spawns.load(Ordering::Relaxed),
            crash_restarts: self.crash_restarts.load(Ordering::Relaxed),
            multiplexed_requests: self.multiplexed_requests.load(Ordering::Relaxed),
            cached_initializes: self.cached_initializes.load(Ordering::Relaxed),
            saved_process_spawns: self.saved_process_spawns.load(Ordering::Relaxed),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum BrokerRequest {
    Rpc {
        server_name: String,
        scope: String,
        project_id: String,
        payload: Value,
    },
    Stats,
    EvictIdle {
        max_idle_ms: i64,
    },
    Shutdown,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum BrokerResponse {
    RpcResult { payload: Option<Value> },
    Stats { stats: McpBrokerStats },
    Evicted { count: usize },
    ShuttingDown,
    Error { message: String },
}

/// Serve `McpBrokerPool` over an owner-only (`0600`) Unix Domain Socket (multi-client threaded).
#[cfg(unix)]
pub fn serve_mcp_broker_unix(
    socket_path: &Path,
    pool: Arc<McpBrokerPool>,
    max_requests: Option<usize>,
) -> Result<(), StoreError> {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixListener;
    use std::time::Duration;

    if let Some(parent) = socket_path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
            let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
        }
    }
    if socket_path.exists() {
        let _ = fs::remove_file(socket_path);
    }
    let listener = UnixListener::bind(socket_path)?;
    let _ = fs::set_permissions(socket_path, fs::Permissions::from_mode(0o600));
    listener.set_nonblocking(true)?;

    let stop = Arc::new(AtomicBool::new(false));
    let handled = Arc::new(AtomicU64::new(0));
    let mut workers = Vec::new();

    while !stop.load(Ordering::Relaxed) {
        if let Some(limit) = max_requests {
            if handled.load(Ordering::Relaxed) as usize >= limit {
                break;
            }
        }
        match listener.accept() {
            Ok((stream, _)) => {
                let pool_c = Arc::clone(&pool);
                let stop_c = Arc::clone(&stop);
                let handled_c = Arc::clone(&handled);
                workers.push(thread::spawn(move || {
                    let _ = stream.set_nonblocking(false);
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
                    let mut reader = BufReader::new(&stream);
                    let mut writer = &stream;
                    loop {
                        let mut line = String::new();
                        let Ok(n) = reader.read_line(&mut line) else {
                            break;
                        };
                        if n == 0 {
                            break;
                        }
                        let trimmed = line.trim();
                        if trimmed.is_empty() {
                            continue;
                        }
                        let (resp, should_stop) =
                            match serde_json::from_str::<BrokerRequest>(trimmed) {
                                Ok(BrokerRequest::Rpc {
                                    server_name,
                                    scope,
                                    project_id,
                                    payload,
                                }) => {
                                    let key = PoolKey {
                                        server_name,
                                        scope,
                                        project_id,
                                    };
                                    match pool_c.forward_rpc(&key, &payload) {
                                        Ok(out) => {
                                            (BrokerResponse::RpcResult { payload: out }, false)
                                        }
                                        Err(e) => (
                                            BrokerResponse::Error {
                                                message: e.to_string(),
                                            },
                                            false,
                                        ),
                                    }
                                }
                                Ok(BrokerRequest::Stats) => (
                                    BrokerResponse::Stats {
                                        stats: pool_c.stats(),
                                    },
                                    false,
                                ),
                                Ok(BrokerRequest::EvictIdle { max_idle_ms }) => (
                                    BrokerResponse::Evicted {
                                        count: pool_c.evict_idle(max_idle_ms),
                                    },
                                    false,
                                ),
                                Ok(BrokerRequest::Shutdown) => (BrokerResponse::ShuttingDown, true),
                                Err(e) => (
                                    BrokerResponse::Error {
                                        message: format!("invalid broker JSON: {e}"),
                                    },
                                    false,
                                ),
                            };
                        if let Ok(mut encoded) = serde_json::to_vec(&resp) {
                            encoded.push(b'\n');
                            if writer.write_all(&encoded).is_err() {
                                break;
                            }
                            let _ = writer.flush();
                        }
                        handled_c.fetch_add(1, Ordering::Relaxed);
                        if should_stop {
                            stop_c.store(true, Ordering::Relaxed);
                            break;
                        }
                    }
                }));
            }
            Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(10));
            }
            Err(_) => break,
        }
    }

    for w in workers {
        let _ = w.join();
    }
    let _ = fs::remove_file(socket_path);
    Ok(())
}

/// Send one request to a running `nexus-mcp-broker` Unix socket.
#[cfg(unix)]
pub fn send_broker_unix(
    socket_path: &Path,
    req: &BrokerRequest,
) -> Result<BrokerResponse, StoreError> {
    use std::os::unix::net::UnixStream;
    use std::time::Duration;

    let mut stream = UnixStream::connect(socket_path)?;
    stream.set_read_timeout(Some(Duration::from_secs(30)))?;
    let mut payload = serde_json::to_vec(req)
        .map_err(|e| StoreError::State(format!("serialize broker req: {e}")))?;
    payload.push(b'\n');
    stream.write_all(&payload)?;
    stream.flush()?;
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    let n = reader.read_line(&mut line)?;
    if n == 0 {
        return Err(StoreError::State("empty broker response".into()));
    }
    serde_json::from_str::<BrokerResponse>(line.trim())
        .map_err(|e| StoreError::State(format!("invalid broker response: {e}")))
}

#[cfg(not(unix))]
pub fn serve_mcp_broker_unix(
    _socket_path: &Path,
    _pool: Arc<McpBrokerPool>,
    _max_requests: Option<usize>,
) -> Result<(), StoreError> {
    Err(StoreError::State(
        "Unix socket broker mode requires Unix platform".into(),
    ))
}

#[cfg(not(unix))]
pub fn send_broker_unix(
    _socket_path: &Path,
    _req: &BrokerRequest,
) -> Result<BrokerResponse, StoreError> {
    Err(StoreError::State(
        "Unix socket broker client requires Unix platform".into(),
    ))
}
