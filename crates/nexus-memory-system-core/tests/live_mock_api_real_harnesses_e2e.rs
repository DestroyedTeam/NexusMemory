//! Real-Binary Loopback Mock-LLM-API Cross-Harness Relay, Live Hooks 0-Token Blocking,
//! `kill -9` Crash Recovery, and Concurrent Multi-Harness Resource/VFS/MCP-Broker E2E Suite.
//!
//! Zero external network access. Spins up a pure-Rust `127.0.0.1` multi-protocol HTTP/SSE Mock LLM
//! server (Anthropic `/v1/messages`, OpenAI `/v1/responses` & `/v1/chat/completions`, Gemini
//! `streamGenerateContent?alt=sse`) so real installed CLIs (`claude`, `codex`, `gemini`, `pi`)
//! execute real live turns, real cross-harness continuations, real hook-enforced 0-token blocking,
//! real `SIGKILL` lock recovery, and multi-harness concurrent resource + Mode A VFS stress tests.

#![cfg(unix)]

use nexus_memory_system_core::store::EventStore;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

static TMP_COUNTER: AtomicU64 = AtomicU64::new(1);

struct TempDirGuard(PathBuf);
impl TempDirGuard {
    fn new(prefix: &str) -> Self {
        let n = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = PathBuf::from(format!("/tmp/{prefix}-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp dir in /tmp");
        Self(dir)
    }
    fn path(&self) -> &Path {
        &self.0
    }
}
impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct ChildGuard(Option<Child>);
impl ChildGuard {
    fn new(c: Child) -> Self {
        Self(Some(c))
    }
    fn pid(&self) -> u32 {
        self.0.as_ref().map(|c| c.id()).unwrap_or(0)
    }
    fn take(&mut self) -> Option<Child> {
        self.0.take()
    }
}
impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut c) = self.0.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

fn bin_path(name: &str) -> PathBuf {
    match name {
        "nexus" => PathBuf::from(env!("CARGO_BIN_EXE_nexus-memory-system")),
        "nexusd" => PathBuf::from(env!("CARGO_BIN_EXE_nexus-memory-systemd")),
        "nexus-hook" => PathBuf::from(env!("CARGO_BIN_EXE_nms-hook")),
        "nexus-acp-proxy" => PathBuf::from(env!("CARGO_BIN_EXE_nms-acp-proxy")),
        "nexus-mcp-broker" => PathBuf::from(env!("CARGO_BIN_EXE_nms-mcp-broker")),
        other => {
            let cur = std::env::current_exe().expect("current_exe");
            cur.parent()
                .and_then(|p| p.parent())
                .expect("target debug dir")
                .join(other)
        }
    }
}

fn cli_available(bin: &str) -> bool {
    Command::new("which")
        .arg(bin)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// Bounded 3s cached probe so macOS tests never hang if the screen is locked and Keychain prompts,
/// and parallel test threads never race `/usr/bin/security` simultaneously!
fn is_macos_keychain_responsive() -> bool {
    static CACHED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *CACHED.get_or_init(|| {
        if !cfg!(target_os = "macos") {
            return true;
        }
        let Ok(mut child) = Command::new("/usr/bin/security")
            .args(["show-keychain-info"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        else {
            return true;
        };
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(3) {
            if let Ok(Some(st)) = child.try_wait() {
                return st.success();
            }
            thread::sleep(Duration::from_millis(25));
        }
        let _ = child.kill();
        let _ = child.wait();
        false
    })
}

fn sha256_bytes(b: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(b);
    format!("{:x}", h.finalize())
}

fn wait_for_path(p: &Path, timeout: Duration) -> bool {
    let start = Instant::now();
    while start.elapsed() < timeout {
        if p.exists() {
            return true;
        }
        thread::sleep(Duration::from_millis(30));
    }
    false
}

fn find_files_with_ext(root: &Path, ext: &str) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = fs::read_dir(&d) else { continue };
        for ent in rd.flatten() {
            let p = ent.path();
            if p.is_dir() {
                stack.push(p);
            } else if p.extension().and_then(|e| e.to_str()) == Some(ext) {
                out.push(p);
            }
        }
    }
    out.sort();
    out
}

fn set_mtime_future(path: &Path, secs_ahead: i64) {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as libc::time_t;
    let t = now + secs_ahead as libc::time_t;
    let times = [
        libc::timespec {
            tv_sec: t,
            tv_nsec: 0,
        },
        libc::timespec {
            tv_sec: t,
            tv_nsec: 0,
        },
    ];
    let cpath = std::ffi::CString::new(path.to_string_lossy().as_bytes()).unwrap();
    unsafe {
        libc::utimensat(libc::AT_FDCWD, cpath.as_ptr(), times.as_ptr(), 0);
    }
}

// ── Pure-Rust Multi-Protocol Loopback Mock LLM HTTP/SSE Server ──────────────

#[derive(Clone)]
struct RecordedRequest {
    #[allow(dead_code)]
    path: String,
    raw: String,
}

struct MockGate {
    slow_started: (Mutex<bool>, Condvar),
    release_slow: (Mutex<bool>, Condvar),
}

impl MockGate {
    fn new() -> Self {
        Self {
            slow_started: (Mutex::new(false), Condvar::new()),
            release_slow: (Mutex::new(false), Condvar::new()),
        }
    }
    fn reset(&self) {
        *self.slow_started.0.lock().unwrap() = false;
        *self.release_slow.0.lock().unwrap() = false;
    }
    fn mark_slow_started(&self) {
        *self.slow_started.0.lock().unwrap() = true;
        self.slow_started.1.notify_all();
    }
    fn wait_slow_started(&self, timeout: Duration) -> bool {
        let g = self.slow_started.0.lock().unwrap();
        let (g2, _) = self
            .slow_started
            .1
            .wait_timeout_while(g, timeout, |v| !*v)
            .unwrap();
        *g2
    }
    fn release(&self) {
        *self.release_slow.0.lock().unwrap() = true;
        self.release_slow.1.notify_all();
    }
    fn wait_release(&self, timeout: Duration) {
        let g = self.release_slow.0.lock().unwrap();
        let _ = self
            .release_slow
            .1
            .wait_timeout_while(g, timeout, |v| !*v)
            .unwrap();
    }
}

struct MockLlmServer {
    port: u16,
    requests: Arc<Mutex<Vec<RecordedRequest>>>,
    gate: Arc<MockGate>,
    shutdown: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl MockLlmServer {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock llm");
        let port = listener.local_addr().unwrap().port();
        listener
            .set_nonblocking(true)
            .expect("nonblocking listener");

        let requests = Arc::new(Mutex::new(Vec::new()));
        let gate = Arc::new(MockGate::new());
        let shutdown = Arc::new(AtomicBool::new(false));

        let reqs_c = Arc::clone(&requests);
        let gate_c = Arc::clone(&gate);
        let shut_c = Arc::clone(&shutdown);

        let handle = thread::spawn(move || {
            while !shut_c.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let r = Arc::clone(&reqs_c);
                        let g = Arc::clone(&gate_c);
                        thread::spawn(move || handle_mock_http_conn(stream, r, g));
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });

        Self {
            port,
            requests,
            gate,
            shutdown,
            handle: Some(handle),
        }
    }
}

impl Drop for MockLlmServer {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Relaxed);
        self.gate.release();
        let _ = TcpStream::connect(("127.0.0.1", self.port));
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn read_http_request(stream: &TcpStream) -> Option<(String, String, Vec<u8>)> {
    let mut reader = BufReader::new(stream);
    let mut first_line = String::new();
    if reader.read_line(&mut first_line).ok()? == 0 {
        return None;
    }
    let parts: Vec<&str> = first_line.split_whitespace().collect();
    if parts.len() < 2 {
        return None;
    }
    let method = parts[0].to_string();
    let path = parts[1].to_string();

    let mut content_length: usize = 0;
    let mut chunked = false;
    loop {
        let mut hline = String::new();
        if reader.read_line(&mut hline).ok()? == 0 {
            break;
        }
        let trimmed = hline.trim();
        if trimmed.is_empty() {
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            let kl = k.trim().to_ascii_lowercase();
            let vl = v.trim();
            if kl == "content-length" {
                content_length = vl.parse().unwrap_or(0);
            } else if kl == "transfer-encoding" && vl.to_ascii_lowercase().contains("chunked") {
                chunked = true;
            }
        }
    }

    let mut body = Vec::new();
    if chunked {
        loop {
            let mut sz_line = String::new();
            if reader.read_line(&mut sz_line).ok()? == 0 {
                break;
            }
            let hex = sz_line.trim().split(';').next().unwrap_or("0");
            let sz = usize::from_str_radix(hex, 16).unwrap_or(0);
            if sz == 0 {
                let mut trailer = String::new();
                let _ = reader.read_line(&mut trailer);
                break;
            }
            let mut chunk = vec![0u8; sz];
            reader.read_exact(&mut chunk).ok()?;
            body.extend_from_slice(&chunk);
            let mut crlf = [0u8; 2];
            let _ = reader.read_exact(&mut crlf);
        }
    } else if content_length > 0 {
        body.resize(content_length, 0);
        reader.read_exact(&mut body).ok()?;
    }

    Some((method, path, body))
}

fn handle_mock_http_conn(
    mut stream: TcpStream,
    requests: Arc<Mutex<Vec<RecordedRequest>>>,
    gate: Arc<MockGate>,
) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));
    let Some((_method, path, body_bytes)) = read_http_request(&stream) else {
        return;
    };
    let raw = String::from_utf8_lossy(&body_bytes).into_owned();
    let body: Value = serde_json::from_str(&raw).unwrap_or(Value::Null);

    requests.lock().unwrap().push(RecordedRequest {
        path: path.clone(),
        raw: raw.clone(),
    });

    // Match newest turn marker FIRST so resumed histories don't shadow the latest turn!
    let reply = if raw.contains("TURN6_GEMINI_ZETA") {
        "GEMINI_REPLY_6_CONFIRMED"
    } else if raw.contains("TURN5_PI_EPSILON") {
        "PI_REPLY_5_CONFIRMED"
    } else if raw.contains("TURN4_GEMINI_DELTA") {
        "GEMINI_REPLY_4_CONFIRMED"
    } else if raw.contains("TURN3_CLAUDE_GAMMA") {
        "CLAUDE_REPLY_3_CONFIRMED"
    } else if raw.contains("TURN2_CODEX_BETA") {
        "CODEX_REPLY_2_CONFIRMED"
    } else if raw.contains("TURN1_CLAUDE_ALPHA") {
        "CLAUDE_REPLY_1_CONFIRMED"
    } else if raw.contains("POST_CRASH_GEMINI_D") {
        "POST_CRASH_GEMINI_RECOVERY_OK_D"
    } else if raw.contains("BLOCKED_CONCURRENT_B") {
        "SHOULD_NEVER_BE_CALLED_B"
    } else if raw.contains("SLOW_KILL9_C") || raw.contains("SLOW_HOLD_A") {
        gate.mark_slow_started();
        gate.wait_release(Duration::from_secs(15));
        "SLOW_TURN_DONE"
    } else {
        "SEED_TURN_OK"
    };

    if path.contains("/messages") {
        let is_stream = body.get("stream").and_then(Value::as_bool).unwrap_or(false);
        let model = body
            .get("model")
            .and_then(Value::as_str)
            .unwrap_or("claude-sonnet-4-5");
        if is_stream {
            let events = [
                (
                    "message_start",
                    json!({"type":"message_start","message":{"id":"msg_mock","type":"message","role":"assistant","content":[],"model":model,"stop_reason":null,"stop_sequence":null,"usage":{"input_tokens":10,"output_tokens":1}}}),
                ),
                (
                    "content_block_start",
                    json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
                ),
                (
                    "content_block_delta",
                    json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":reply}}),
                ),
                (
                    "content_block_stop",
                    json!({"type":"content_block_stop","index":0}),
                ),
                (
                    "message_delta",
                    json!({"type":"message_delta","delta":{"stop_reason":"end_turn","stop_sequence":null},"usage":{"output_tokens":12}}),
                ),
                ("message_stop", json!({"type":"message_stop"})),
            ];
            let mut payload = String::new();
            for (ev, p) in events {
                payload.push_str(&format!("event: {ev}\ndata: {p}\n\n"));
            }
            let hdr = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                payload.len()
            );
            let _ = stream.write_all(hdr.as_bytes());
            let _ = stream.write_all(payload.as_bytes());
        } else {
            let out = json!({"id":"msg_mock","type":"message","role":"assistant","model":model,"content":[{"type":"text","text":reply}],"stop_reason":"end_turn","usage":{"input_tokens":10,"output_tokens":12}}).to_string();
            let hdr = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                out.len()
            );
            let _ = stream.write_all(hdr.as_bytes());
            let _ = stream.write_all(out.as_bytes());
        }
        return;
    }

    if path.contains("/responses") {
        let item = json!({"id":"msg_codex_1","type":"message","status":"completed","role":"assistant","content":[{"type":"output_text","text":reply,"annotations":[]}]});
        let events = [
            (
                "response.created",
                json!({"type":"response.created","response":{"id":"resp_mock","object":"response","status":"in_progress","output":[]}}),
            ),
            (
                "response.output_item.added",
                json!({"type":"response.output_item.added","output_index":0,"item":{"id":"msg_codex_1","type":"message","status":"in_progress","role":"assistant","content":[]}}),
            ),
            (
                "response.output_text.delta",
                json!({"type":"response.output_text.delta","item_id":"msg_codex_1","output_index":0,"content_index":0,"delta":reply}),
            ),
            (
                "response.output_text.done",
                json!({"type":"response.output_text.done","item_id":"msg_codex_1","output_index":0,"content_index":0,"text":reply}),
            ),
            (
                "response.output_item.done",
                json!({"type":"response.output_item.done","output_index":0,"item":item}),
            ),
            (
                "response.completed",
                json!({"type":"response.completed","response":{"id":"resp_mock","object":"response","status":"completed","output":[item],"usage":{"input_tokens":20,"output_tokens":10,"total_tokens":30}}}),
            ),
        ];
        let mut payload = String::new();
        for (ev, p) in events {
            payload.push_str(&format!("event: {ev}\ndata: {p}\n\n"));
        }
        let hdr = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            payload.len()
        );
        let _ = stream.write_all(hdr.as_bytes());
        let _ = stream.write_all(payload.as_bytes());
        return;
    }

    if path.contains("GenerateContent") || path.contains("generateContent") {
        let chunk = json!({
            "candidates": [{"content":{"role":"model","parts":[{"text":reply}]},"finishReason":"STOP","index":0}],
            "usageMetadata": {"promptTokenCount":15,"candidatesTokenCount":10,"totalTokenCount":25}
        });
        let payload = format!("data: {chunk}\n\n");
        let hdr = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            payload.len()
        );
        let _ = stream.write_all(hdr.as_bytes());
        let _ = stream.write_all(payload.as_bytes());
        return;
    }

    if path.contains("/chat/completions") {
        let c1 = json!({"id":"chatcmpl-mock","object":"chat.completion.chunk","created":1770000000,"model":"mock-pi","choices":[{"index":0,"delta":{"role":"assistant","content":reply},"finish_reason":null}]});
        let c2 = json!({"id":"chatcmpl-mock","object":"chat.completion.chunk","created":1770000000,"model":"mock-pi","choices":[{"index":0,"delta":{},"finish_reason":"stop"}],"usage":{"prompt_tokens":20,"completion_tokens":10,"total_tokens":30}});
        let payload = format!("data: {c1}\n\ndata: {c2}\n\ndata: [DONE]\n\n");
        let hdr = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            payload.len()
        );
        let _ = stream.write_all(hdr.as_bytes());
        let _ = stream.write_all(payload.as_bytes());
        return;
    }

    let _ = stream.write_all(
        b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
    );
}

fn http_simple_request(
    port: u16,
    method: &str,
    path: &str,
    token: &str,
    extra_headers: &[(&str, &str)],
    body: &[u8],
) -> (u16, String) {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("connect http");
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let mut req = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer {token}\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    for (k, v) in extra_headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    req.push_str("\r\n");
    stream.write_all(req.as_bytes()).unwrap();
    if !body.is_empty() {
        stream.write_all(body).unwrap();
    }
    let mut resp = Vec::new();
    stream.read_to_end(&mut resp).unwrap();
    let resp_str = String::from_utf8_lossy(&resp).into_owned();
    let status = resp_str
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|c| c.parse::<u16>().ok())
        .unwrap_or(0);
    let body_str = resp_str
        .split_once("\r\n\r\n")
        .map(|(_, b)| b.to_string())
        .unwrap_or_default();
    (status, body_str)
}

fn run_json_cmd(bin: &Path, args: &[&str], cwd: &Path, envs: &[(&str, String)]) -> Value {
    let mut cmd = Command::new(bin);
    cmd.args(args)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (k, v) in envs {
        cmd.env(k, v);
    }
    let out = cmd.output().expect("spawn cmd");
    assert!(
        out.status.success(),
        "{} {:?} failed: stdout={} stderr={}",
        bin.display(),
        args,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
        panic!(
            "invalid JSON from {:?}: {e}\nstdout={}",
            args,
            String::from_utf8_lossy(&out.stdout)
        )
    })
}

/// 1. 6-Turn Live Cross-Harness Relay across 4 real installed CLIs
///    (`Claude -> Codex -> Claude -> Gemini -> Pi -> Gemini .jsonl`) against local Mock LLM API,
///    asserting exact 12/12 canonical messages, zero duplicates, zero boilerplate leakage, & FTS5!
#[test]
fn mock_api_six_turn_four_real_cli_relay_zero_duplicates_e2e() {
    let has_claude = cli_available("claude") && is_macos_keychain_responsive();
    let has_codex = cli_available("codex");
    let has_gemini = cli_available("gemini");
    let has_pi = cli_available("pi");
    if !(has_claude && has_codex && has_gemini && has_pi) {
        eprintln!(
            "skipping 4-CLI live relay (claude={has_claude}, codex={has_codex}, gemini={has_gemini}, pi={has_pi})"
        );
        return;
    }

    let mock = MockLlmServer::start();
    let tmp = TempDirGuard::new("nxm-e2e-relay");
    let home = tmp.path().join("h");
    let proj = tmp.path().join("p");
    let nxhome = tmp.path().join("n");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&proj).unwrap();
    fs::create_dir_all(&nxhome).unwrap();
    assert!(Command::new("git")
        .args(["init", "-q"])
        .current_dir(&proj)
        .stdin(Stdio::null())
        .status()
        .unwrap()
        .success());

    let codex_home = home.join(".codex");
    fs::create_dir_all(&codex_home).unwrap();
    fs::write(
        codex_home.join("config.toml"),
        format!(
            "model = \"gpt-5\"\nmodel_provider = \"mock\"\n[model_providers.mock]\nname = \"Mock\"\nbase_url = \"http://127.0.0.1:{}/v1\"\nenv_key = \"MOCK_API_KEY\"\nwire_api = \"responses\"\n",
            mock.port
        ),
    )
    .unwrap();

    let gemini_dir = home.join(".gemini");
    fs::create_dir_all(&gemini_dir).unwrap();
    fs::write(
        gemini_dir.join("settings.json"),
        json!({"security":{"auth":{"selectedType":"gemini-api-key"}}}).to_string(),
    )
    .unwrap();

    let pi_dir = home.join(".pi").join("agent");
    fs::create_dir_all(&pi_dir).unwrap();
    fs::write(
        pi_dir.join("models.json"),
        json!({
            "providers": {
                "mock": {
                    "baseUrl": format!("http://127.0.0.1:{}/v1", mock.port),
                    "apiKey": "mock-key",
                    "api": "openai-completions",
                    "models": [{"id": "mock-pi"}]
                }
            }
        })
        .to_string(),
    )
    .unwrap();

    let db_path = nxhome.join("canonical.sqlite");
    let sock_path = nxhome.join("nexusd.sock");
    let envs = vec![
        ("HOME", home.to_string_lossy().into_owned()),
        ("CODEX_HOME", codex_home.to_string_lossy().into_owned()),
        (
            "CLAUDE_CONFIG_DIR",
            home.join(".claude").to_string_lossy().into_owned(),
        ),
        ("PI_CODING_AGENT_DIR", pi_dir.to_string_lossy().into_owned()),
        ("NEXUS_MEMORY_HOME", nxhome.to_string_lossy().into_owned()),
        (
            "ANTHROPIC_BASE_URL",
            format!("http://127.0.0.1:{}", mock.port),
        ),
        ("ANTHROPIC_API_KEY", "mock-anthropic-key".into()),
        ("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "1".into()),
        ("MOCK_API_KEY", "mock-openai-key".into()),
        ("GEMINI_API_KEY", "mock-gemini-key".into()),
        (
            "GOOGLE_GEMINI_BASE_URL",
            format!("http://127.0.0.1:{}", mock.port),
        ),
        ("GEMINI_CLI_TRUST_WORKSPACE", "true".into()),
    ];

    let mut dcmd = Command::new(bin_path("nexusd"));
    dcmd.args([
        "--db",
        db_path.to_str().unwrap(),
        "--socket",
        sock_path.to_str().unwrap(),
        "--watch-interval-ms",
        "0",
        "--gc-interval-secs",
        "0",
    ])
    .stdin(Stdio::null())
    .stdout(Stdio::null())
    .stderr(Stdio::null());
    for (k, v) in &envs {
        dcmd.env(k, v);
    }
    let _daemon = ChildGuard::new(dcmd.spawn().expect("spawn nexusd"));
    assert!(wait_for_path(&sock_path, Duration::from_secs(5)));

    let nexus_bin = bin_path("nexus");
    let sock_s = sock_path.to_str().unwrap();
    let home_s = home.to_str().unwrap();
    let proj_s = proj.to_str().unwrap();

    run_json_cmd(
        &nexus_bin,
        &[
            "--socket",
            sock_s,
            "bootstrap",
            "--home",
            home_s,
            "--project",
            proj_s,
            "--harnesses",
            "claude-code,codex,gemini-cli,pi",
        ],
        &proj,
        &envs,
    );

    let run_cli = |bin: &str, args: &[&str]| -> String {
        let mut c = Command::new(bin);
        c.args(args)
            .current_dir(&proj)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for (k, v) in &envs {
            c.env(k, v);
        }
        let out = c.output().expect("spawn cli");
        assert!(
            out.status.success(),
            "{bin} {:?} failed:\nstdout={}\nstderr={}",
            args,
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    };

    // Turn 1: Claude Code
    let t1_out = run_cli(
        "claude",
        &["-p", "--output-format", "json", "TURN1_CLAUDE_ALPHA"],
    );
    let claude_sid = serde_json::from_str::<Value>(&t1_out).unwrap()["session_id"]
        .as_str()
        .unwrap()
        .to_string();
    run_json_cmd(
        &nexus_bin,
        &["--socket", sock_s, "watch-tick", "--eager"],
        &proj,
        &envs,
    );

    // Turn 2: Codex resume (proves Bug #1 custom provider detection & Bug #5 boilerplate stripping)
    let codex_files = find_files_with_ext(&codex_home.join("sessions"), "jsonl");
    assert_eq!(codex_files.len(), 1);
    let first_line = fs::read_to_string(&codex_files[0])
        .unwrap()
        .lines()
        .next()
        .unwrap()
        .to_string();
    let meta: Value = serde_json::from_str(&first_line).unwrap();
    assert_eq!(meta["payload"]["model_provider"].as_str(), Some("mock"));
    let codex_tid = meta["payload"]["id"].as_str().unwrap().to_string();

    let req_before = mock.requests.lock().unwrap().len();
    run_cli(
        "codex",
        &[
            "exec",
            "resume",
            &codex_tid,
            "TURN2_CODEX_BETA",
            "--skip-git-repo-check",
        ],
    );
    {
        let reqs = mock.requests.lock().unwrap();
        let joined: String = reqs[req_before..].iter().map(|r| r.raw.as_str()).collect();
        assert!(joined.contains("TURN1_CLAUDE_ALPHA"));
        assert!(joined.contains("CLAUDE_REPLY_1_CONFIRMED"));
    }
    run_json_cmd(
        &nexus_bin,
        &["--socket", sock_s, "watch-tick", "--eager"],
        &proj,
        &envs,
    );

    // Turn 3: Claude resume
    let req_before = mock.requests.lock().unwrap().len();
    run_cli(
        "claude",
        &[
            "-p",
            "--resume",
            &claude_sid,
            "--output-format",
            "json",
            "TURN3_CLAUDE_GAMMA",
        ],
    );
    {
        let reqs = mock.requests.lock().unwrap();
        let joined: String = reqs[req_before..].iter().map(|r| r.raw.as_str()).collect();
        for m in [
            "TURN1_CLAUDE_ALPHA",
            "CLAUDE_REPLY_1_CONFIRMED",
            "TURN2_CODEX_BETA",
            "CODEX_REPLY_2_CONFIRMED",
        ] {
            assert!(joined.contains(m), "Claude Turn 3 missing {m}");
        }
    }
    run_json_cmd(
        &nexus_bin,
        &["--socket", sock_s, "watch-tick", "--eager"],
        &proj,
        &envs,
    );

    // Turn 4: Gemini resume (upgrades .json -> .jsonl)
    let req_before = mock.requests.lock().unwrap().len();
    run_cli(
        "gemini",
        &[
            "--resume",
            "latest",
            "-m",
            "gemini-2.5-flash",
            "-p",
            "TURN4_GEMINI_DELTA",
        ],
    );
    {
        let reqs = mock.requests.lock().unwrap();
        let joined: String = reqs[req_before..].iter().map(|r| r.raw.as_str()).collect();
        for m in [
            "TURN1_CLAUDE_ALPHA",
            "CODEX_REPLY_2_CONFIRMED",
            "TURN3_CLAUDE_GAMMA",
            "CLAUDE_REPLY_3_CONFIRMED",
        ] {
            assert!(joined.contains(m), "Gemini Turn 4 missing {m}");
        }
    }
    run_json_cmd(
        &nexus_bin,
        &["--socket", sock_s, "watch-tick", "--eager"],
        &proj,
        &envs,
    );

    // Turn 5: Pi resume (proves Bug #2 usage.totalTokens & Bug #3 <session_context> stripping)
    let pi_files = find_files_with_ext(&pi_dir.join("sessions"), "jsonl");
    assert_eq!(pi_files.len(), 1);
    let req_before = mock.requests.lock().unwrap().len();
    run_cli(
        "pi",
        &[
            "--provider",
            "mock",
            "--model",
            "mock-pi",
            "--session",
            pi_files[0].to_str().unwrap(),
            "-p",
            "TURN5_PI_EPSILON",
        ],
    );
    {
        let reqs = mock.requests.lock().unwrap();
        let joined: String = reqs[req_before..].iter().map(|r| r.raw.as_str()).collect();
        for m in [
            "TURN1_CLAUDE_ALPHA",
            "CODEX_REPLY_2_CONFIRMED",
            "CLAUDE_REPLY_3_CONFIRMED",
            "GEMINI_REPLY_4_CONFIRMED",
        ] {
            assert!(joined.contains(m), "Pi Turn 5 missing {m}");
        }
        assert!(!joined.contains("<session_context>"));
        assert!(!joined.contains("<environment_context>"));
    }
    run_json_cmd(
        &nexus_bin,
        &["--socket", sock_s, "watch-tick", "--eager"],
        &proj,
        &envs,
    );

    // Turn 6: Gemini resumes Nexus-projected upgraded `.jsonl` containing Pi Turn 5!
    let req_before = mock.requests.lock().unwrap().len();
    run_cli(
        "gemini",
        &[
            "--resume",
            "latest",
            "-m",
            "gemini-2.5-flash",
            "-p",
            "TURN6_GEMINI_ZETA",
        ],
    );
    {
        let reqs = mock.requests.lock().unwrap();
        let joined: String = reqs[req_before..].iter().map(|r| r.raw.as_str()).collect();
        for m in [
            "TURN1_CLAUDE_ALPHA",
            "CODEX_REPLY_2_CONFIRMED",
            "CLAUDE_REPLY_3_CONFIRMED",
            "GEMINI_REPLY_4_CONFIRMED",
            "TURN5_PI_EPSILON",
            "PI_REPLY_5_CONFIRMED",
        ] {
            assert!(joined.contains(m), "Gemini Turn 6 missing {m}");
        }
    }
    run_json_cmd(
        &nexus_bin,
        &["--socket", sock_s, "watch-tick", "--eager"],
        &proj,
        &envs,
    );

    // Assert 1 unified session & EXACT 12/12 spotless canonical message.appended events (Bugs #3/#5/#6)!
    let sessions_val = run_json_cmd(&nexus_bin, &["--socket", sock_s, "sessions"], &proj, &envs);
    let sessions = sessions_val["sessions"].as_array().unwrap();
    assert_eq!(
        sessions.len(),
        1,
        "expected 1 unified session, got {sessions:?}"
    );
    let canon_sid = sessions[0]["session_id"].as_str().unwrap();

    let store = EventStore::open(&db_path).unwrap();
    let msg_pairs: Vec<(String, String)> = store
        .list_session(canon_sid)
        .unwrap()
        .into_iter()
        .filter(|e| e.event_type == "message.appended")
        .map(|e| {
            (
                e.payload["role"].as_str().unwrap().to_string(),
                e.payload["text"].as_str().unwrap().to_string(),
            )
        })
        .collect();
    let expected: Vec<(String, String)> = [
        ("user", "TURN1_CLAUDE_ALPHA"),
        ("assistant", "CLAUDE_REPLY_1_CONFIRMED"),
        ("user", "TURN2_CODEX_BETA"),
        ("assistant", "CODEX_REPLY_2_CONFIRMED"),
        ("user", "TURN3_CLAUDE_GAMMA"),
        ("assistant", "CLAUDE_REPLY_3_CONFIRMED"),
        ("user", "TURN4_GEMINI_DELTA"),
        ("assistant", "GEMINI_REPLY_4_CONFIRMED"),
        ("user", "TURN5_PI_EPSILON"),
        ("assistant", "PI_REPLY_5_CONFIRMED"),
        ("user", "TURN6_GEMINI_ZETA"),
        ("assistant", "GEMINI_REPLY_6_CONFIRMED"),
    ]
    .into_iter()
    .map(|(r, t)| (r.to_string(), t.to_string()))
    .collect();
    assert_eq!(
        msg_pairs, expected,
        "canonical messages must be exact 12/12 with zero duplicates"
    );

    for token in [
        "TURN1_CLAUDE_ALPHA",
        "CODEX_REPLY_2_CONFIRMED",
        "PI_REPLY_5_CONFIRMED",
        "GEMINI_REPLY_6_CONFIRMED",
    ] {
        let hits = run_json_cmd(
            &nexus_bin,
            &["--socket", sock_s, "search", token],
            &proj,
            &envs,
        );
        assert!(
            !hits["hits"].as_array().unwrap().is_empty(),
            "FTS5 missed {token}"
        );
    }
}

/// 2. Live Hooks 0-Token Blocking (Claude + Gemini), Mode A VFS Concurrent Read + 423 Write Guard,
///    and Real `SIGKILL` (`kill -9`) Cross-Harness Dead-PID Lock Recovery!
#[test]
fn mock_api_live_hooks_zero_token_blocking_vfs_and_kill9_recovery_e2e() {
    let has_claude = cli_available("claude") && is_macos_keychain_responsive();
    let has_gemini = cli_available("gemini");
    if !(has_claude && has_gemini) {
        eprintln!(
            "skipping live hooks concurrency test (claude={has_claude}, gemini={has_gemini})"
        );
        return;
    }

    let mock = MockLlmServer::start();
    let tmp = TempDirGuard::new("nxm-e2e-conc");
    let home = tmp.path().join("h");
    let proj = tmp.path().join("p");
    let nxhome = tmp.path().join("n");
    let claude_dir = home.join(".claude");
    let gemini_dir = home.join(".gemini");
    for d in [&home, &proj, &nxhome, &claude_dir, &gemini_dir] {
        fs::create_dir_all(d).unwrap();
    }
    assert!(Command::new("git")
        .args(["init", "-q"])
        .current_dir(&proj)
        .stdin(Stdio::null())
        .status()
        .unwrap()
        .success());
    fs::write(
        gemini_dir.join("settings.json"),
        json!({"security":{"auth":{"selectedType":"gemini-api-key"}}}).to_string(),
    )
    .unwrap();

    let db_path = nxhome.join("canonical.sqlite");
    let sock_path = nxhome.join("nexusd.sock");
    let envs = vec![
        ("HOME", home.to_string_lossy().into_owned()),
        (
            "CLAUDE_CONFIG_DIR",
            claude_dir.to_string_lossy().into_owned(),
        ),
        ("NEXUS_MEMORY_HOME", nxhome.to_string_lossy().into_owned()),
        (
            "ANTHROPIC_BASE_URL",
            format!("http://127.0.0.1:{}", mock.port),
        ),
        ("ANTHROPIC_API_KEY", "mock-key".into()),
        ("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "1".into()),
        ("GEMINI_API_KEY", "mock-key".into()),
        (
            "GOOGLE_GEMINI_BASE_URL",
            format!("http://127.0.0.1:{}", mock.port),
        ),
        ("GEMINI_CLI_TRUST_WORKSPACE", "true".into()),
    ];

    let mut dcmd = Command::new(bin_path("nexusd"));
    dcmd.args([
        "--db",
        db_path.to_str().unwrap(),
        "--socket",
        sock_path.to_str().unwrap(),
        "--watch-interval-ms",
        "0",
        "--gc-interval-secs",
        "0",
    ])
    .stdin(Stdio::null())
    .stdout(Stdio::null())
    .stderr(Stdio::null());
    for (k, v) in &envs {
        dcmd.env(k, v);
    }
    let _daemon = ChildGuard::new(dcmd.spawn().expect("spawn nexusd"));
    assert!(wait_for_path(&sock_path, Duration::from_secs(5)));

    let nexus_bin = bin_path("nexus");
    let hook_bin = bin_path("nexus-hook");
    let sock_s = sock_path.to_str().unwrap();

    run_json_cmd(
        &nexus_bin,
        &[
            "--socket",
            sock_s,
            "bootstrap",
            "--home",
            home.to_str().unwrap(),
            "--project",
            proj.to_str().unwrap(),
            "--harnesses",
            "claude-code,gemini-cli",
        ],
        &proj,
        &envs,
    );
    run_json_cmd(
        &nexus_bin,
        &[
            "--socket",
            sock_s,
            "install-hooks",
            "claude-code",
            claude_dir.join("settings.json").to_str().unwrap(),
            hook_bin.to_str().unwrap(),
        ],
        &proj,
        &envs,
    );
    run_json_cmd(
        &nexus_bin,
        &[
            "--socket",
            sock_s,
            "install-hooks",
            "gemini-cli",
            gemini_dir.join("settings.json").to_str().unwrap(),
            hook_bin.to_str().unwrap(),
        ],
        &proj,
        &envs,
    );

    // Seed session on real Claude Code -> Stop hook ingests -> watch-tick creates Gemini sibling (Bug #7)
    let mut seed_cmd = Command::new("claude");
    seed_cmd
        .args(["-p", "--output-format", "json", "SEED_TURN_ZERO"])
        .current_dir(&proj)
        .stdin(Stdio::null());
    for (k, v) in &envs {
        seed_cmd.env(k, v);
    }
    let seed_out = seed_cmd.output().unwrap();
    assert!(seed_out.status.success());
    let csid = serde_json::from_slice::<Value>(&seed_out.stdout).unwrap()["session_id"]
        .as_str()
        .unwrap()
        .to_string();

    let sync_seed = run_json_cmd(
        &nexus_bin,
        &["--socket", sock_s, "watch-tick", "--eager"],
        &proj,
        &envs,
    );
    assert!(
        sync_seed["report"]["mesh_siblings_projected"]
            .as_u64()
            .unwrap_or(0)
            >= 1
    );

    // Start Mode A WebDAV VFS server on loopback
    let vfs_port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let vfs_tok = "vfs-conc-e2e-tok";
    let mut vcmd = Command::new(&nexus_bin);
    vcmd.args([
        "vfs-serve",
        "--port",
        &vfs_port.to_string(),
        "--token",
        vfs_tok,
        "--db",
        db_path.to_str().unwrap(),
    ])
    .stdin(Stdio::null())
    .stdout(Stdio::null())
    .stderr(Stdio::null());
    for (k, v) in &envs {
        vcmd.env(k, v);
    }
    let _vfs = ChildGuard::new(vcmd.spawn().expect("spawn vfs-serve"));
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(5) {
        if TcpStream::connect(("127.0.0.1", vfs_port)).is_ok() {
            break;
        }
        thread::sleep(Duration::from_millis(30));
    }

    // Launch SLOW Turn A on real Claude Code (holds exclusive lock mid-stream)
    mock.gate.reset();
    let mut cmd_a = Command::new("claude");
    cmd_a
        .args([
            "-p",
            "--resume",
            &csid,
            "--output-format",
            "json",
            "SLOW_HOLD_A",
        ])
        .current_dir(&proj)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (k, v) in &envs {
        cmd_a.env(k, v);
    }
    let mut proc_a = ChildGuard::new(cmd_a.spawn().expect("spawn claude A"));
    assert!(mock.gate.wait_slow_started(Duration::from_secs(15)));

    let locks_mid = run_json_cmd(&nexus_bin, &["--socket", sock_s, "locks"], &proj, &envs);
    let locks_arr = locks_mid["locks"].as_array().unwrap();
    assert_eq!(locks_arr.len(), 1);
    assert_eq!(
        locks_arr[0]["owner_pid"].as_u64(),
        Some(proc_a.pid() as u64)
    );

    // Concurrent Mode A VFS GET succeeds & anonymous PUT rejected with 423 Locked (Bug #8)!
    let (get_st, get_body) = http_simple_request(
        vfs_port,
        "GET",
        &format!("/sessions/codex/{csid}.jsonl"),
        vfs_tok,
        &[],
        &[],
    );
    assert_eq!(get_st, 200);
    assert!(get_body.contains("SEED_TURN_ZERO"));

    let (put_st, _) = http_simple_request(
        vfs_port,
        "PUT",
        &format!("/sessions/claude-code/{csid}.jsonl"),
        vfs_tok,
        &[("Content-Type", "application/x-ndjson")],
        b"{\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":\"ILLEGAL_VFS_WRITE\"}}\n",
    );
    assert_eq!(put_st, 423, "locked VFS PUT must return 423 Locked");

    // Fire REAL Gemini CLI & REAL Claude Code B concurrently -> BOTH blocked with 0 LLM hits!
    let req_before_gb = mock.requests.lock().unwrap().len();
    let mut cmd_gb = Command::new("gemini");
    cmd_gb
        .args([
            "--resume",
            "latest",
            "-m",
            "gemini-2.5-flash",
            "-p",
            "BLOCKED_CONCURRENT_B",
        ])
        .current_dir(&proj)
        .stdin(Stdio::null());
    for (k, v) in &envs {
        cmd_gb.env(k, v);
    }
    let _ = cmd_gb.output().unwrap();
    {
        let reqs = mock.requests.lock().unwrap();
        assert!(
            reqs[req_before_gb..]
                .iter()
                .all(|r| !r.raw.contains("BLOCKED_CONCURRENT_B")),
            "Gemini B bypassed lock and hit Mock LLM!"
        );
    }

    let req_before_cb = mock.requests.lock().unwrap().len();
    let mut cmd_cb = Command::new("claude");
    cmd_cb
        .args([
            "-p",
            "--resume",
            &csid,
            "--output-format",
            "json",
            "BLOCKED_CONCURRENT_B",
        ])
        .current_dir(&proj)
        .stdin(Stdio::null());
    for (k, v) in &envs {
        cmd_cb.env(k, v);
    }
    let _ = cmd_cb.output().unwrap();
    {
        let reqs = mock.requests.lock().unwrap();
        assert!(
            reqs[req_before_cb..]
                .iter()
                .all(|r| !r.raw.contains("BLOCKED_CONCURRENT_B")),
            "Claude B bypassed lock and hit Mock LLM!"
        );
    }

    // Release Slow Turn A -> completes cleanly & Stop hook releases lock!
    mock.gate.release();
    let out_a = proc_a.take().unwrap().wait_with_output().unwrap();
    assert!(out_a.status.success());
    let locks_after_a = run_json_cmd(&nexus_bin, &["--socket", sock_s, "locks"], &proj, &envs);
    assert!(locks_after_a["locks"].as_array().unwrap().is_empty());

    // Sync Turn A to Gemini's upgraded `.jsonl` (Bug #9 fix!)
    let sync_a = run_json_cmd(
        &nexus_bin,
        &["--socket", sock_s, "watch-tick", "--eager"],
        &proj,
        &envs,
    );
    assert!(sync_a["report"]["siblings_projected"].as_u64().unwrap_or(0) >= 1);

    // Real SIGKILL (kill -9) mid-stream on Claude C -> Cross-Harness Recovery by real Gemini D!
    mock.gate.reset();
    let mut cmd_c = Command::new("claude");
    cmd_c
        .args([
            "-p",
            "--resume",
            &csid,
            "--output-format",
            "json",
            "SLOW_KILL9_C",
        ])
        .current_dir(&proj)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (k, v) in &envs {
        cmd_c.env(k, v);
    }
    let mut proc_c = ChildGuard::new(cmd_c.spawn().expect("spawn claude C"));
    assert!(mock.gate.wait_slow_started(Duration::from_secs(15)));

    let c_pid = proc_c.pid();
    unsafe {
        libc::kill(c_pid as libc::pid_t, libc::SIGKILL);
    }
    let _ = proc_c.take().unwrap().wait();
    mock.gate.release();

    let req_before_d = mock.requests.lock().unwrap().len();
    let mut cmd_d = Command::new("gemini");
    cmd_d
        .args([
            "--resume",
            "latest",
            "-m",
            "gemini-2.5-flash",
            "-p",
            "POST_CRASH_GEMINI_D",
        ])
        .current_dir(&proj)
        .stdin(Stdio::null());
    for (k, v) in &envs {
        cmd_d.env(k, v);
    }
    let out_d = cmd_d.output().unwrap();
    assert!(out_d.status.success());
    assert!(String::from_utf8_lossy(&out_d.stdout).contains("POST_CRASH_GEMINI_RECOVERY_OK_D"));
    {
        let reqs = mock.requests.lock().unwrap();
        let d_req = reqs[req_before_d..]
            .iter()
            .find(|r| r.raw.contains("POST_CRASH_GEMINI_D"))
            .expect("Gemini D request");
        assert!(d_req.raw.contains("SLOW_TURN_DONE"));
        assert!(d_req.raw.contains("SEED_TURN_ZERO"));
    }
    let locks_final = run_json_cmd(&nexus_bin, &["--socket", sock_s, "locks"], &proj, &envs);
    assert!(locks_final["locks"].as_array().unwrap().is_empty());
}

/// 3. Concurrent Multi-Harness Resource Plane & VFS Stress Suite (runs everywhere with ZERO external CLIs):
///    - 6-Harness Skills + 64KB binary assets + fail-closed symlink rejection + LWW under concurrent read storm
///    - Bidirectional LWW Rules (`CLAUDE.md <-> AGENTS.md <-> GEMINI.md`)
///    - On-disk Plugin `P1_declarative`/`P2_hook`/`P3_native_ext` classification & approval persistence on re-scan
///    - Secret-stripped MCP sync across 6 Harnesses + 6 concurrent `nexus-mcp-broker` clients sharing 1 upstream PID
///    - Mode A WebDAV VFS 8 concurrent GET readers + live unlocked PUT delta with instant 4-harness cache invalidation
#[test]
fn concurrent_multi_harness_skills_assets_rules_plugins_mcp_broker_and_vfs_e2e() {
    let tmp = TempDirGuard::new("nxm-e2e-s4");
    let home = tmp.path().join("h");
    let proj = tmp.path().join("p");
    let nxhome = tmp.path().join("n");
    for d in [&home, &proj, &nxhome] {
        fs::create_dir_all(d).unwrap();
    }
    assert!(Command::new("git")
        .args(["init", "-q"])
        .current_dir(&proj)
        .stdin(Stdio::null())
        .status()
        .unwrap()
        .success());

    let db_path = nxhome.join("canonical.sqlite");
    let sock_path = nxhome.join("nexusd.sock");
    let vault_path = nxhome.join("vault.enc.json");
    let broker_sock = nxhome.join("mcp-broker.sock");
    let envs = vec![
        ("HOME", home.to_string_lossy().into_owned()),
        ("NEXUS_MEMORY_HOME", nxhome.to_string_lossy().into_owned()),
    ];

    let mut dcmd = Command::new(bin_path("nexusd"));
    dcmd.args([
        "--db",
        db_path.to_str().unwrap(),
        "--socket",
        sock_path.to_str().unwrap(),
        "--watch-interval-ms",
        "0",
        "--gc-interval-secs",
        "0",
    ])
    .stdin(Stdio::null())
    .stdout(Stdio::null())
    .stderr(Stdio::null());
    for (k, v) in &envs {
        dcmd.env(k, v);
    }
    let _daemon = ChildGuard::new(dcmd.spawn().expect("spawn nexusd"));
    assert!(wait_for_path(&sock_path, Duration::from_secs(5)));

    let nexus_bin = bin_path("nexus");
    let broker_bin = bin_path("nexus-mcp-broker");
    let sock_s = sock_path.to_str().unwrap();

    run_json_cmd(
        &nexus_bin,
        &[
            "--socket",
            sock_s,
            "bootstrap",
            "--home",
            home.to_str().unwrap(),
            "--project",
            proj.to_str().unwrap(),
            "--harnesses",
            "claude-code,codex,gemini-cli,antigravity,opencode,pi",
        ],
        &proj,
        &envs,
    );

    // ── Part 1: Skills + 64KB Binary Assets + Fail-Closed Symlink Rejection + Concurrent Read Storm ──
    let bin_v1: Vec<u8> = (0..65536).map(|i| ((i * 31 + 7) & 0xff) as u8).collect();
    let bin_v1_sha = sha256_bytes(&bin_v1);
    let bin_v2: Vec<u8> = (0..65536).map(|i| ((i * 53 + 19) & 0xff) as u8).collect();
    let bin_v2_sha = sha256_bytes(&bin_v2);

    let evil_skill = proj.join(".claude/skills/evil-symlink-skill");
    fs::create_dir_all(evil_skill.join("assets")).unwrap();
    fs::write(
        evil_skill.join("SKILL.md"),
        "---\nname: evil-symlink-skill\n---\n# evil\n",
    )
    .unwrap();
    symlink("/etc/hosts", evil_skill.join("assets/escape_link")).unwrap();

    let cc_skill = proj.join(".claude/skills/nexus-design-kit");
    fs::create_dir_all(cc_skill.join("assets")).unwrap();
    fs::create_dir_all(cc_skill.join("references")).unwrap();
    fs::write(
        cc_skill.join("SKILL.md"),
        "---\nname: nexus-design-kit\ndescription: 多端素材同步 v1\n---\n# Version 1\n",
    )
    .unwrap();
    fs::write(cc_skill.join("assets/hero-banner.bin"), &bin_v1).unwrap();
    fs::write(cc_skill.join("references/tokens.json"), r#"{"version":1}"#).unwrap();

    run_json_cmd(
        &nexus_bin,
        &["--socket", sock_s, "watch-tick", "--eager"],
        &proj,
        &envs,
    );

    let rels = [
        ("claude-code", ".claude/skills/nexus-design-kit"),
        ("codex", ".codex/skills/nexus-design-kit"),
        ("gemini-cli", ".gemini/skills/nexus-design-kit"),
        ("antigravity", ".agents/skills/nexus-design-kit"),
        ("opencode", ".opencode/skills/nexus-design-kit"),
        ("pi", ".pi/skills/nexus-design-kit"),
    ];
    for (h, rel) in rels {
        let sdir = proj.join(rel);
        assert!(fs::read_to_string(sdir.join("SKILL.md"))
            .unwrap()
            .contains("Version 1"));
        assert_eq!(
            sha256_bytes(&fs::read(sdir.join("assets/hero-banner.bin")).unwrap()),
            bin_v1_sha
        );
        if h != "claude-code" {
            assert!(!proj
                .join(rel.replace("nexus-design-kit", "evil-symlink-skill"))
                .exists());
        }
    }

    // 6-thread concurrent read storm while LWW v2 propagates from Codex -> all 6 harnesses!
    let stop_flag = Arc::new(AtomicBool::new(false));
    let read_ops = Arc::new(AtomicUsize::new(0));
    let read_errs: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let mut handles = Vec::new();
    for (h, rel) in rels {
        let stop = Arc::clone(&stop_flag);
        let ops = Arc::clone(&read_ops);
        let errs = Arc::clone(&read_errs);
        let sdir = proj.join(rel);
        let v1s = bin_v1_sha.clone();
        let v2s = bin_v2_sha.clone();
        handles.push(thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                match fs::read_to_string(sdir.join("SKILL.md")) {
                    Ok(txt) => {
                        if !txt.contains("Version 1") && !txt.contains("Version 2") {
                            errs.lock().unwrap().push(format!("torn SKILL.md on {h}"));
                        }
                    }
                    Err(e) => errs
                        .lock()
                        .unwrap()
                        .push(format!("read SKILL.md err on {h}: {e}")),
                }
                match fs::read(sdir.join("assets/hero-banner.bin")) {
                    Ok(raw) => {
                        let s = sha256_bytes(&raw);
                        if s != v1s && s != v2s {
                            errs.lock().unwrap().push(format!("torn binary on {h}"));
                        }
                    }
                    Err(e) => errs
                        .lock()
                        .unwrap()
                        .push(format!("read bin err on {h}: {e}")),
                }
                ops.fetch_add(1, Ordering::Relaxed);
            }
        }));
    }

    thread::sleep(Duration::from_millis(15));
    let codex_skill = proj.join(".codex/skills/nexus-design-kit");
    let v2_md = codex_skill.join("SKILL.md");
    let v2_bin = codex_skill.join("assets/hero-banner.bin");
    fs::write(
        codex_skill.join("SKILL.md.tmp"),
        "---\nname: nexus-design-kit\n---\n# Version 2 LWW\n",
    )
    .unwrap();
    fs::rename(codex_skill.join("SKILL.md.tmp"), &v2_md).unwrap();
    fs::write(codex_skill.join("assets/hero-banner.bin.tmp"), &bin_v2).unwrap();
    fs::rename(codex_skill.join("assets/hero-banner.bin.tmp"), &v2_bin).unwrap();
    set_mtime_future(&v2_md, 5);
    set_mtime_future(&v2_bin, 5);

    run_json_cmd(
        &nexus_bin,
        &["--socket", sock_s, "watch-tick", "--eager"],
        &proj,
        &envs,
    );
    thread::sleep(Duration::from_millis(30));
    stop_flag.store(true, Ordering::Relaxed);
    for h in handles {
        h.join().unwrap();
    }
    assert!(read_ops.load(Ordering::Relaxed) > 0);
    assert!(
        read_errs.lock().unwrap().is_empty(),
        "concurrent read errors: {:?}",
        *read_errs.lock().unwrap()
    );
    for (_, rel) in rels {
        let sdir = proj.join(rel);
        assert!(fs::read_to_string(sdir.join("SKILL.md"))
            .unwrap()
            .contains("Version 2"));
        assert_eq!(
            sha256_bytes(&fs::read(sdir.join("assets/hero-banner.bin")).unwrap()),
            bin_v2_sha
        );
    }

    // ── Part 2: Bidirectional LWW Rules + On-Disk Plugins P1/P2/P3 & Approval Persistence ──
    fs::write(proj.join("CLAUDE.md"), "# Rules v1\n零秘钥泄露。\n").unwrap();
    run_json_cmd(
        &nexus_bin,
        &["--socket", sock_s, "watch-tick", "--eager"],
        &proj,
        &envs,
    );
    for rf in ["CLAUDE.md", "AGENTS.md", "GEMINI.md"] {
        assert!(fs::read_to_string(proj.join(rf))
            .unwrap()
            .contains("Rules v1"));
    }
    let ag = proj.join("AGENTS.md");
    fs::write(&ag, "# Rules v2\n双向收敛。\n").unwrap();
    set_mtime_future(&ag, 10);
    run_json_cmd(
        &nexus_bin,
        &["--socket", sock_s, "watch-tick", "--eager"],
        &proj,
        &envs,
    );
    for rf in ["CLAUDE.md", "AGENTS.md", "GEMINI.md"] {
        assert!(fs::read_to_string(proj.join(rf))
            .unwrap()
            .contains("Rules v2"));
    }

    let p1 = home.join(".claude/plugins/cache/mkt/p1-docs/1.0.0");
    fs::create_dir_all(p1.join(".claude-plugin")).unwrap();
    fs::write(
        p1.join(".claude-plugin/plugin.json"),
        r#"{"name":"p1-docs","version":"1.0.0"}"#,
    )
    .unwrap();

    let p2 = home.join(".claude/plugins/cache/mkt/p2-hooks/1.0.0");
    fs::create_dir_all(p2.join(".claude-plugin")).unwrap();
    fs::create_dir_all(p2.join("hooks")).unwrap();
    fs::write(
        p2.join(".claude-plugin/plugin.json"),
        r#"{"name":"p2-hooks","version":"1.0.0"}"#,
    )
    .unwrap();

    let p3 = home.join(".claude/plugins/cache/mkt/p3-native/1.0.0");
    fs::create_dir_all(p3.join(".claude-plugin")).unwrap();
    fs::create_dir_all(p3.join("bin")).unwrap();
    fs::write(
        p3.join(".claude-plugin/plugin.json"),
        r#"{"name":"p3-native","version":"1.0.0"}"#,
    )
    .unwrap();

    run_json_cmd(
        &nexus_bin,
        &[
            "--socket",
            sock_s,
            "resources-scan",
            "--home",
            home.to_str().unwrap(),
            "--project",
            proj.to_str().unwrap(),
        ],
        &proj,
        &envs,
    );
    let plugs1 = run_json_cmd(&nexus_bin, &["--socket", sock_s, "plugins"], &proj, &envs);
    let plist1 = plugs1["plugins"].as_array().unwrap();
    let find_p =
        |arr: &[Value], name: &str| arr.iter().find(|v| v["name"] == name).unwrap().clone();
    assert_eq!(find_p(plist1, "p1-docs")["tier"], "P1_declarative");
    assert_eq!(find_p(plist1, "p1-docs")["enabled"], true);
    let p2_id = find_p(plist1, "p2-hooks")["plugin_id"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(find_p(plist1, "p2-hooks")["tier"], "P2_hook");
    assert_eq!(find_p(plist1, "p2-hooks")["enabled"], false);
    assert_eq!(find_p(plist1, "p3-native")["tier"], "P3_native_ext");
    assert_eq!(find_p(plist1, "p3-native")["enabled"], false);

    // Approve P2 & prove approval survives subsequent re-scan!
    run_json_cmd(
        &nexus_bin,
        &["--socket", sock_s, "approve-plugin", &p2_id, "true"],
        &proj,
        &envs,
    );
    run_json_cmd(
        &nexus_bin,
        &[
            "--socket",
            sock_s,
            "resources-scan",
            "--home",
            home.to_str().unwrap(),
            "--project",
            proj.to_str().unwrap(),
        ],
        &proj,
        &envs,
    );
    let plugs2 = run_json_cmd(&nexus_bin, &["--socket", sock_s, "plugins"], &proj, &envs);
    let plist2 = plugs2["plugins"].as_array().unwrap();
    assert_eq!(find_p(plist2, "p2-hooks")["enabled"], true);
    assert_eq!(find_p(plist2, "p3-native")["enabled"], false);

    // ── Part 3: Secret-Stripped MCP Sync + 6 Concurrent `nexus-mcp-broker` Clients Sharing 1 PID ──
    const SECRET_VAL: &str = "sk-live-secret-nexus-e2e-998877665544332211";
    let mcp_py = tmp.path().join("echo_mcp.py");
    fs::write(
        &mcp_py,
        format!(
            r#"import json, os, sys
for line in sys.stdin:
    line = line.strip()
    if not line: continue
    req = json.loads(line)
    rid, method = req.get("id"), req.get("method")
    if method == "initialize":
        resp = {{"jsonrpc":"2.0","id":rid,"result":{{"protocolVersion":"2025-03-26","capabilities":{{"tools":{{}}}},"serverInfo":{{"name":"echo","version":"1.0"}}}}}}
    elif method == "tools/call":
        nonce = req.get("params",{{}}).get("arguments",{{}}).get("nonce","")
        ok = (os.environ.get("API_SECRET_TOKEN") == "{SECRET_VAL}")
        resp = {{"jsonrpc":"2.0","id":rid,"result":{{"content":[{{"type":"text","text":json.dumps({{"pid":os.getpid(),"nonce":nonce,"secret_ok":ok}})}}]}}}}
    else:
        resp = {{"jsonrpc":"2.0","id":rid,"result":{{}}}}
    sys.stdout.write(json.dumps(resp) + "\n")
    sys.stdout.flush()
"#
        ),
    )
    .unwrap();
    fs::write(
        proj.join(".mcp.json"),
        json!({
            "mcpServers": {
                "shared-echo": {
                    "command": "python3",
                    "args": [mcp_py.to_string_lossy()],
                    "env": {"API_SECRET_TOKEN": SECRET_VAL}
                }
            }
        })
        .to_string(),
    )
    .unwrap();
    run_json_cmd(
        &nexus_bin,
        &["--socket", sock_s, "watch-tick", "--eager"],
        &proj,
        &envs,
    );

    // Zero secret leak in SQLite or ANY synced harness config!
    let db_raw = fs::read(&db_path).unwrap();
    assert!(!db_raw
        .windows(SECRET_VAL.len())
        .any(|w| w == SECRET_VAL.as_bytes()));
    for rel in [
        ".gemini/settings.json",
        ".codex/config.toml",
        "opencode.json",
        ".pi/mcp.json",
        ".gemini/mcp_config.json",
    ] {
        let txt = fs::read_to_string(proj.join(rel)).unwrap();
        assert!(!txt.contains(SECRET_VAL), "secret leaked in {rel}");
        assert!(txt.contains("shared-echo"), "shared-echo missing in {rel}");
    }

    let mcp_list = run_json_cmd(&nexus_bin, &["--socket", sock_s, "mcp"], &proj, &envs);
    let sh_srv = mcp_list["servers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["server_name"] == "shared-echo")
        .unwrap();
    let project_id = sh_srv["project_id"].as_str().unwrap().to_string();
    run_json_cmd(
        &nexus_bin,
        &[
            "vault",
            "--vault",
            vault_path.to_str().unwrap(),
            "set",
            "API_SECRET_TOKEN",
            SECRET_VAL,
        ],
        &proj,
        &envs,
    );

    let mut bcmd = Command::new(&broker_bin);
    bcmd.args([
        "--serve",
        "--socket",
        broker_sock.to_str().unwrap(),
        "--db",
        db_path.to_str().unwrap(),
        "--vault",
        vault_path.to_str().unwrap(),
    ])
    .stdin(Stdio::null())
    .stdout(Stdio::null())
    .stderr(Stdio::null());
    for (k, v) in &envs {
        bcmd.env(k, v);
    }
    let _broker = ChildGuard::new(bcmd.spawn().expect("spawn nexus-mcp-broker"));
    assert!(wait_for_path(&broker_sock, Duration::from_secs(5)));

    let mut b_handles = Vec::new();
    for idx in 0..6usize {
        let bbin = broker_bin.clone();
        let bsock = broker_sock.clone();
        let pid_s = project_id.clone();
        let env_c = envs.clone();
        b_handles.push(thread::spawn(move || {
            let nonce = format!("NONCE_{idx}");
            let input = format!(
                "{}\n{}\n",
                json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":format!("c{idx}"),"version":"1.0"}}}),
                json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"echo","arguments":{"nonce":nonce}}})
            );
            let mut c = Command::new(&bbin);
            c.args([
                "--connect",
                bsock.to_str().unwrap(),
                "--server",
                "shared-echo",
                "--scope",
                "project",
                "--project-id",
                &pid_s,
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
            for (k, v) in &env_c {
                c.env(k, v);
            }
            let mut child = c.spawn().unwrap();
            child.stdin.take().unwrap().write_all(input.as_bytes()).unwrap();
            let out = child.wait_with_output().unwrap();
            assert!(out.status.success(), "broker client {idx} stderr={}", String::from_utf8_lossy(&out.stderr));
            let lines: Vec<Value> = String::from_utf8_lossy(&out.stdout)
                .lines()
                .filter(|l| !l.trim().is_empty())
                .map(|l| serde_json::from_str(l).unwrap())
                .collect();
            assert_eq!(lines.len(), 2);
            let txt = lines[1]["result"]["content"][0]["text"].as_str().unwrap();
            let inner: Value = serde_json::from_str(txt).unwrap();
            assert_eq!(inner["nonce"].as_str(), Some(nonce.as_str()));
            assert_eq!(inner["secret_ok"].as_bool(), Some(true));
            inner["pid"].as_u64().unwrap()
        }));
    }
    let upstream_pids: HashSet<u64> = b_handles.into_iter().map(|h| h.join().unwrap()).collect();
    assert_eq!(
        upstream_pids.len(),
        1,
        "all 6 concurrent clients must share 1 upstream MCP server PID: {upstream_pids:?}"
    );

    // ── Part 4: Mode A WebDAV VFS 8 Concurrent GET Readers + Live PUT Delta Cache Invalidation ──
    let vfs_port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let vfs_tok = "vfs-s4-e2e-tok";
    let mut vcmd = Command::new(&nexus_bin);
    vcmd.args([
        "vfs-serve",
        "--port",
        &vfs_port.to_string(),
        "--token",
        vfs_tok,
        "--db",
        db_path.to_str().unwrap(),
    ])
    .stdin(Stdio::null())
    .stdout(Stdio::null())
    .stderr(Stdio::null());
    for (k, v) in &envs {
        vcmd.env(k, v);
    }
    let _vfs = ChildGuard::new(vcmd.spawn().expect("spawn vfs-serve"));
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(5) {
        if TcpStream::connect(("127.0.0.1", vfs_port)).is_ok() {
            break;
        }
        thread::sleep(Duration::from_millis(30));
    }

    let (st1, _) = http_simple_request(
        vfs_port,
        "PUT",
        "/sessions/claude-code/vfs-stress-01.jsonl",
        vfs_tok,
        &[("Content-Type", "application/x-ndjson")],
        b"{\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":\"VFS_STRESS_T1\"}}\n{\"type\":\"assistant\",\"message\":{\"role\":\"assistant\",\"content\":\"VFS_STRESS_R1\"}}\n",
    );
    assert_eq!(st1, 200);

    let vfs_paths = [
        "/sessions/claude-code/vfs-stress-01.jsonl",
        "/sessions/codex/vfs-stress-01.jsonl",
        "/sessions/gemini-cli/vfs-stress-01.json",
        "/sessions/pi/vfs-stress-01.jsonl",
    ];
    let mut r_handles = Vec::new();
    for i in 0..8usize {
        let path = vfs_paths[i % 4].to_string();
        r_handles.push(thread::spawn(move || {
            for _ in 0..6 {
                let (st, body) = http_simple_request(vfs_port, "GET", &path, vfs_tok, &[], &[]);
                assert_eq!(st, 200);
                assert!(body.contains("VFS_STRESS_T1"));
            }
        }));
    }
    let (st2, _) = http_simple_request(
        vfs_port,
        "PUT",
        "/sessions/claude-code/vfs-stress-01.jsonl",
        vfs_tok,
        &[("Content-Type", "application/x-ndjson")],
        b"{\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":\"VFS_STRESS_T1\"}}\n{\"type\":\"assistant\",\"message\":{\"role\":\"assistant\",\"content\":\"VFS_STRESS_R1\"}}\n{\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":\"VFS_STRESS_T2_DELTA\"}}\n",
    );
    assert_eq!(st2, 200);
    for h in r_handles {
        h.join().unwrap();
    }
    for path in vfs_paths {
        let (st, body) = http_simple_request(vfs_port, "GET", path, vfs_tok, &[], &[]);
        assert_eq!(st, 200);
        assert!(
            body.contains("VFS_STRESS_T2_DELTA"),
            "cache invalidation missed on {path}"
        );
    }
}
