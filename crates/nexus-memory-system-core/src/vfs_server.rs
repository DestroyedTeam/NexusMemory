//! Zero-Driver Mode A Loopback RFC 4918 WebDAV VFS Server (`nexus vfs-serve`).
//!
//! Exposes `NexusVfsBackend` strictly on `127.0.0.1:<port>` (mountable via macOS `mount_webdav`,
//! Linux `davfs2`/`gio`, Windows WebDAV, or standard HTTP/WebDAV clients) with:
//! - Zero physical session copies on disk (on-demand LRU-cached projections from `canonical.sqlite`)
//! - Strict SQLite WAL exemption (`403 Forbidden` for `.sqlite`/`.db`/`.vscdb`/`-wal`/`-shm`)
//! - Strict path traversal & symlink escape rejection (`403 Forbidden`)
//! - Kernel-style FIFO write-lock enforcement (`PUT` returns `423 Locked` when another Harness holds the lock!)
//! - Live write-back (`PUT /sessions/<harness>/<session_id>.jsonl` appends delta turns to `canonical.sqlite`
//!   and immediately invalidates sibling Harness VFS caches!).

use crate::coordinator::{OsProcessProbe, ProcessLivenessProbe};
use crate::store::{EventStore, StoreError};
use crate::time_util::now_epoch_ms;
use crate::vfs::{is_vfs_exempt_path, NexusVfsBackend, VfsError, VFS_CLASS_I_HARNESSES};
use serde_json::json;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const MAX_VFS_PUT_BYTES: usize = 8 * 1024 * 1024; // 8 MiB per virtual file PUT

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn percent_decode_path(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn is_safe_vfs_host(host: &str) -> bool {
    let h = host.trim().to_ascii_lowercase();
    if h.is_empty() || matches!(h.as_str(), "127.0.0.1" | "localhost" | "[::1]") {
        return true;
    }
    for prefix in ["127.0.0.1:", "localhost:", "[::1]:"] {
        if let Some(port) = h.strip_prefix(prefix) {
            return !port.is_empty()
                && port.len() <= 5
                && port.bytes().all(|b| b.is_ascii_digit())
                && port.parse::<u16>().map(|p| p > 0).unwrap_or(false);
        }
    }
    false
}

fn has_unsafe_path_components(raw_path: &str, decoded: &str) -> bool {
    if raw_path.contains('\0') || decoded.contains('\0') || decoded.contains('\\') {
        return true;
    }
    for seg in decoded.split('/') {
        if seg == ".." {
            return true;
        }
    }
    false
}

fn strip_session_extension(fname: &str) -> &str {
    fname
        .strip_suffix(".jsonl")
        .or_else(|| fname.strip_suffix(".json"))
        .unwrap_or(fname)
}

#[allow(clippy::too_many_arguments)]
fn handle_vfs_request(
    store: &mut EventStore,
    vfs: &mut NexusVfsBackend,
    method: &str,
    decoded_path: &str,
    depth: u8,
    caller_harness_hdr: Option<&str>,
    caller_pid_hdr: Option<u32>,
    req_body: &[u8],
    probe: &dyn ProcessLivenessProbe,
) -> (&'static str, &'static str, Vec<(String, String)>, Vec<u8>) {
    let vpath = PathBuf::from(decoded_path);
    if is_vfs_exempt_path(&vpath) {
        let body = serde_json::to_vec_pretty(&json!({
            "error": format!("VFS SQLite WAL exemption: refusing access to {decoded_path}")
        }))
        .unwrap_or_default();
        return (
            "403 Forbidden",
            "application/json; charset=utf-8",
            Vec::new(),
            body,
        );
    }

    if method == "OPTIONS" {
        return (
            "200 OK",
            "text/plain; charset=utf-8",
            vec![
                ("DAV".into(), "1, 2".into()),
                ("Allow".into(), "OPTIONS, PROPFIND, GET, HEAD, PUT".into()),
            ],
            Vec::new(),
        );
    }

    let trimmed = decoded_path.trim_matches('/');
    let segs: Vec<&str> = if trimmed.is_empty() {
        Vec::new()
    } else {
        trimmed.split('/').collect()
    };

    if method == "PROPFIND" {
        let entries = match vfs.list_virtual_entries(store, decoded_path) {
            Ok(e) => e,
            Err(VfsError::NotFound(m)) => {
                return (
                    "404 Not Found",
                    "text/plain; charset=utf-8",
                    Vec::new(),
                    m.into_bytes(),
                );
            }
            Err(e) => {
                return (
                    "403 Forbidden",
                    "text/plain; charset=utf-8",
                    Vec::new(),
                    e.to_string().into_bytes(),
                );
            }
        };
        let base_href = if trimmed.is_empty() {
            "/".to_string()
        } else {
            format!("/{trimmed}/")
        };
        let mut xml =
            String::from(r#"<?xml version="1.0" encoding="utf-8"?><D:multistatus xmlns:D="DAV:">"#);
        xml.push_str(&format!(
            "<D:response><D:href>{}</D:href><D:propstat><D:prop><D:resourcetype><D:collection/></D:resourcetype></D:prop><D:status>HTTP/1.1 200 OK</D:status></D:propstat></D:response>",
            xml_escape(&base_href)
        ));
        if depth > 0 {
            for ent in entries {
                let child_href = if ent.is_dir {
                    format!("{base_href}{}/", ent.name)
                } else {
                    format!("{base_href}{}", ent.name)
                };
                if ent.is_dir {
                    xml.push_str(&format!(
                        "<D:response><D:href>{}</D:href><D:propstat><D:prop><D:resourcetype><D:collection/></D:resourcetype><D:getetag>\"{}\"</D:getetag></D:prop><D:status>HTTP/1.1 200 OK</D:status></D:propstat></D:response>",
                        xml_escape(&child_href),
                        xml_escape(&ent.etag)
                    ));
                } else {
                    xml.push_str(&format!(
                        "<D:response><D:href>{}</D:href><D:propstat><D:prop><D:resourcetype/><D:getcontentlength>{}</D:getcontentlength><D:getetag>\"{}\"</D:getetag></D:prop><D:status>HTTP/1.1 200 OK</D:status></D:propstat></D:response>",
                        xml_escape(&child_href),
                        ent.size_bytes,
                        xml_escape(&ent.etag)
                    ));
                }
            }
        }
        xml.push_str("</D:multistatus>");
        return (
            "207 Multi-Status",
            "application/xml; charset=utf-8",
            vec![("DAV".into(), "1, 2".into())],
            xml.into_bytes(),
        );
    }

    match (method, segs.as_slice()) {
        ("GET" | "HEAD", ["sessions", harness, fname]) => {
            if !VFS_CLASS_I_HARNESSES.contains(harness) {
                return (
                    "404 Not Found",
                    "text/plain; charset=utf-8",
                    Vec::new(),
                    b"unknown VFS harness\n".to_vec(),
                );
            }
            let sid = strip_session_extension(fname);
            let cwd = store
                .session_metadata(sid)
                .ok()
                .flatten()
                .and_then(|m| m.workspace_cwd)
                .unwrap_or_else(|| ".".into());
            let hits_before = vfs.stats().hits;
            match vfs.read_virtual_session(store, &vpath, sid, harness, &cwd) {
                Ok(bytes) => {
                    let cache_hdr = if vfs.stats().hits > hits_before {
                        "hit"
                    } else {
                        "miss"
                    };
                    let head_seq = store.session_head_sequence(sid).unwrap_or(0);
                    let headers = vec![
                        ("ETag".into(), format!("\"{sid}-{head_seq}\"")),
                        ("X-Nexus-Vfs-Cache".into(), cache_hdr.into()),
                    ];
                    let body = if method == "HEAD" { Vec::new() } else { bytes };
                    ("200 OK", "application/octet-stream", headers, body)
                }
                Err(VfsError::SqliteExempt(m)) => (
                    "403 Forbidden",
                    "application/json; charset=utf-8",
                    Vec::new(),
                    serde_json::to_vec(&json!({ "error": m })).unwrap_or_default(),
                ),
                Err(VfsError::NotFound(m)) => (
                    "404 Not Found",
                    "application/json; charset=utf-8",
                    Vec::new(),
                    serde_json::to_vec(&json!({ "error": m })).unwrap_or_default(),
                ),
                Err(e) => (
                    "500 Internal Server Error",
                    "application/json; charset=utf-8",
                    Vec::new(),
                    serde_json::to_vec(&json!({ "error": e.to_string() })).unwrap_or_default(),
                ),
            }
        }
        ("GET" | "HEAD", ["skills", scope, skill_name, rest @ ..]) if !rest.is_empty() => {
            let rel = PathBuf::from(rest.join("/"));
            let project_id = "";
            let res = vfs
                .read_virtual_skill_file(store, skill_name, scope, project_id, &rel)
                .or_else(|_| {
                    let all = store.list_skills(Some(scope), None)?;
                    let Some(sk) = all.into_iter().find(|s| s.skill_name == *skill_name) else {
                        return Err(VfsError::NotFound(format!(
                            "skill '{skill_name}' not found"
                        )));
                    };
                    vfs.read_virtual_skill_file(store, skill_name, scope, &sk.project_id, &rel)
                });
            match res {
                Ok(bytes) => {
                    let body = if method == "HEAD" { Vec::new() } else { bytes };
                    ("200 OK", "text/plain; charset=utf-8", Vec::new(), body)
                }
                Err(VfsError::NotFound(m)) => (
                    "404 Not Found",
                    "application/json; charset=utf-8",
                    Vec::new(),
                    serde_json::to_vec(&json!({ "error": m })).unwrap_or_default(),
                ),
                Err(e) => (
                    "403 Forbidden",
                    "application/json; charset=utf-8",
                    Vec::new(),
                    serde_json::to_vec(&json!({ "error": e.to_string() })).unwrap_or_default(),
                ),
            }
        }
        ("PUT", ["sessions", harness, fname]) => {
            if !VFS_CLASS_I_HARNESSES.contains(harness) {
                return (
                    "404 Not Found",
                    "application/json; charset=utf-8",
                    Vec::new(),
                    serde_json::to_vec(&json!({ "error": "unknown VFS harness" }))
                        .unwrap_or_default(),
                );
            }
            let sid = strip_session_extension(fname);
            let caller_h = caller_harness_hdr.unwrap_or("webdav-client");
            match vfs.write_virtual_session(
                store,
                &vpath,
                sid,
                harness,
                caller_h,
                caller_pid_hdr,
                req_body,
                now_epoch_ms(),
                probe,
            ) {
                Ok(rep) => (
                    "200 OK",
                    "application/json; charset=utf-8",
                    Vec::new(),
                    serde_json::to_vec_pretty(&rep).unwrap_or_default(),
                ),
                Err(VfsError::Busy { holder }) => (
                    "423 Locked",
                    "application/json; charset=utf-8",
                    Vec::new(),
                    serde_json::to_vec_pretty(&json!({
                        "error": "EBUSY",
                        "session_id": holder.session_id,
                        "holder_harness": holder.harness_id,
                        "holder_actor": holder.actor_id,
                        "fencing_token": holder.fencing_token
                    }))
                    .unwrap_or_default(),
                ),
                Err(VfsError::SqliteExempt(m)) => (
                    "403 Forbidden",
                    "application/json; charset=utf-8",
                    Vec::new(),
                    serde_json::to_vec_pretty(&json!({ "error": m })).unwrap_or_default(),
                ),
                Err(e) => (
                    "400 Bad Request",
                    "application/json; charset=utf-8",
                    Vec::new(),
                    serde_json::to_vec_pretty(&json!({ "error": e.to_string() }))
                        .unwrap_or_default(),
                ),
            }
        }
        ("GET", ["_vfs", "stats"]) => (
            "200 OK",
            "application/json; charset=utf-8",
            Vec::new(),
            serde_json::to_vec_pretty(&vfs.stats()).unwrap_or_default(),
        ),
        _ => (
            "404 Not Found",
            "application/json; charset=utf-8",
            Vec::new(),
            serde_json::to_vec(&json!({ "error": "Not Found" })).unwrap_or_default(),
        ),
    }
}

/// Run the zero-driver Mode A WebDAV VFS server strictly on `127.0.0.1:<port>`.
pub fn serve_vfs_webdav_loopback(
    db_path: &Path,
    bind_port: u16,
    auth_token: &str,
    max_requests: Option<usize>,
) -> Result<SocketAddr, StoreError> {
    let listener = TcpListener::bind(("127.0.0.1", bind_port))?;
    let addr = listener.local_addr()?;
    let mut store = EventStore::open(db_path)?;
    let mut vfs = NexusVfsBackend::default();
    let probe = OsProcessProbe;
    let mut handled = 0usize;
    let expected_bearer = format!("Bearer {auth_token}");

    for incoming in listener.incoming() {
        let mut stream = match incoming {
            Ok(s) => s,
            Err(_) => continue,
        };
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));

        let mut reader = BufReader::new(&stream);
        let mut request_line = String::new();
        if reader.read_line(&mut request_line).unwrap_or(0) == 0 {
            continue;
        }
        let mut content_length: usize = 0;
        let mut depth: u8 = 1;
        let mut host_hdr: Option<String> = None;
        let mut caller_harness: Option<String> = None;
        let mut caller_pid: Option<u32> = None;
        let mut auth_ok = auth_token.is_empty();
        let mut header_count = 0usize;
        let mut headers_too_large = request_line.len() > 8192;

        loop {
            let mut hdr = String::new();
            if reader.read_line(&mut hdr).unwrap_or(0) == 0 {
                break;
            }
            if hdr.len() > 8192 {
                headers_too_large = true;
                break;
            }
            let t = hdr.trim();
            if t.is_empty() {
                break;
            }
            header_count += 1;
            if header_count > 64 {
                headers_too_large = true;
                break;
            }
            if let Some((k, v)) = t.split_once(':') {
                let val = v.trim();
                if k.eq_ignore_ascii_case("content-length") {
                    content_length = val.parse::<usize>().unwrap_or(usize::MAX);
                } else if k.eq_ignore_ascii_case("depth") {
                    depth = if val == "0" { 0 } else { 1 };
                } else if k.eq_ignore_ascii_case("host") {
                    host_hdr = Some(val.to_string());
                } else if k.eq_ignore_ascii_case("authorization") && val == expected_bearer {
                    auth_ok = true;
                } else if k.eq_ignore_ascii_case("x-nexus-harness") && !val.is_empty() {
                    caller_harness = Some(val.to_string());
                } else if k.eq_ignore_ascii_case("x-nexus-pid") {
                    caller_pid = val.parse::<u32>().ok();
                }
            }
        }

        let parts: Vec<&str> = request_line.split_whitespace().collect();
        let method = parts.first().copied().unwrap_or("");
        let target = parts.get(1).copied().unwrap_or("/");
        let raw_path = target.split_once('?').map(|(p, _)| p).unwrap_or(target);
        let decoded = percent_decode_path(raw_path);
        let bad_host = host_hdr
            .as_deref()
            .map(|h| !is_safe_vfs_host(h))
            .unwrap_or(false);

        let (status, ctype, extra_hdrs, body) = if headers_too_large {
            (
                "431 Request Header Fields Too Large",
                "text/plain; charset=utf-8",
                Vec::new(),
                b"Headers Too Large\n".to_vec(),
            )
        } else if bad_host {
            (
                "403 Forbidden",
                "application/json; charset=utf-8",
                Vec::new(),
                b"{\"error\":\"invalid Host header\"}\n".to_vec(),
            )
        } else if !auth_ok && method != "OPTIONS" {
            (
                "401 Unauthorized",
                "text/plain; charset=utf-8",
                Vec::new(),
                b"Unauthorized\n".to_vec(),
            )
        } else if has_unsafe_path_components(raw_path, &decoded) {
            (
                "403 Forbidden",
                "application/json; charset=utf-8",
                Vec::new(),
                b"{\"error\":\"path traversal rejected\"}\n".to_vec(),
            )
        } else if content_length > MAX_VFS_PUT_BYTES {
            (
                "413 Payload Too Large",
                "application/json; charset=utf-8",
                Vec::new(),
                b"{\"error\":\"payload exceeds 8 MiB VFS limit\"}\n".to_vec(),
            )
        } else {
            let mut req_body = vec![0u8; content_length];
            let read_ok = if content_length > 0 {
                reader.read_exact(&mut req_body).is_ok()
            } else {
                true
            };
            if !read_ok {
                (
                    "400 Bad Request",
                    "application/json; charset=utf-8",
                    Vec::new(),
                    b"{\"error\":\"incomplete body\"}\n".to_vec(),
                )
            } else {
                handle_vfs_request(
                    &mut store,
                    &mut vfs,
                    method,
                    &decoded,
                    depth,
                    caller_harness.as_deref(),
                    caller_pid,
                    &req_body,
                    &probe,
                )
            }
        };

        let mut head = format!(
            "HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nX-Content-Type-Options: nosniff\r\nCache-Control: no-store\r\nConnection: close\r\n",
            body.len()
        );
        for (k, v) in extra_hdrs {
            head.push_str(&format!("{k}: {v}\r\n"));
        }
        head.push_str("\r\n");
        let _ = stream.write_all(head.as_bytes());
        let _ = stream.write_all(&body);
        let _ = stream.flush();

        handled += 1;
        if max_requests.map(|m| handled >= m).unwrap_or(false) {
            break;
        }
    }
    Ok(addr)
}
