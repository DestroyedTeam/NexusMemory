//! Tier-1 Live Incremental Tailer, Hierarchy Registry, Echo-Loop Suppressor, and Projector
//! (`claude-code` <-> Canonical Store <-> `codex`).
//!
//! Guarantees:
//! - Safe `\n`-bounded byte-offset incremental ingestion (ignores half-flushed trailing lines).
//! - Deterministic echo-loop suppression via `(native_locator, content_sha256)` so projecting a
//!   transcript to Harness B never re-ingests Harness B's projected bytes back into the store.
//! - Gateway-safe role alternation coalescing on `claude-code` & `codex` projections + strict
//!   `call_id` pairing on `codex` tool calls so resumed sessions never trigger `400 Invalid Params`.
//! - Generates ready-to-install blocking hook configs (`UserPromptSubmit`, `PreToolUse`, `Stop`,
//!   `SessionStart`) for Claude Code (`settings.json`) and Codex (`hooks.json`).

use crate::coordinator::{allocate_next_fencing_token, ProcessLivenessProbe};
use crate::store::{EventDraft, EventStore, StoreError};
use crate::time_util::{epoch_ms_to_rfc3339, now_rfc3339_utc, rfc3339_to_epoch_ms};
use crate::SessionEvent;
use rusqlite::{params, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom, Write};
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HarnessBinding {
    pub session_id: String,
    pub harness_id: String,
    pub native_session_id: String,
    pub native_locator: String,
    pub ingest_byte_offset: u64,
    pub projected_sequence: u64,
    pub sync_mode: String,
    pub updated_at_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IngestReport {
    pub session_id: String,
    pub harness_id: String,
    pub native_locator: String,
    pub events_appended: usize,
    pub new_byte_offset: u64,
    pub head_sequence: u64,
    pub echo_suppressed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectionReport {
    pub session_id: String,
    pub target_harness: String,
    pub native_locator: String,
    pub projected_sequence: u64,
    pub written_bytes: usize,
    pub content_sha256: String,
    pub merged_consecutive_turns: usize,
}

/// Runtime metadata read from `<codex_home>/config.toml` & `<codex_home>/auth.json`
/// so projected Codex `0.173.0+` rollouts, `state_5.sqlite` rows, and `thread_history_1.sqlite`
/// records match the user's real Codex CLI & ChatGPT/Codex App account & model configuration.
#[derive(Debug, Clone)]
pub struct CodexRuntimeProfile {
    pub model_provider: String,
    pub model: String,
    pub creator_user_id: Option<String>,
    pub creator_account_id: Option<String>,
}

fn base64url_decode_segment(input: &str) -> Option<Vec<u8>> {
    let mut buf = Vec::with_capacity((input.len() * 3) / 4);
    let mut acc: u32 = 0;
    let mut bits: u32 = 0;
    for b in input.bytes() {
        let val = match b {
            b'A'..=b'Z' => (b - b'A') as u32,
            b'a'..=b'z' => (b - b'a' + 26) as u32,
            b'0'..=b'9' => (b - b'0' + 52) as u32,
            b'-' | b'+' => 62,
            b'_' | b'/' => 63,
            b'=' => break,
            b' ' | b'\n' | b'\r' | b'\t' => continue,
            _ => return None,
        };
        acc = (acc << 6) | val;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            buf.push(((acc >> bits) & 0xff) as u8);
        }
    }
    Some(buf)
}

pub fn read_codex_runtime_profile(codex_home: Option<&Path>) -> CodexRuntimeProfile {
    let mut profile = CodexRuntimeProfile {
        model_provider: detect_codex_model_provider(codex_home),
        model: "gpt-5.4".into(),
        creator_user_id: None,
        creator_account_id: None,
    };
    let Some(home) = codex_home else {
        return profile;
    };
    if let Ok(raw) = fs::read_to_string(home.join("config.toml")) {
        for line in raw.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            if trimmed.starts_with('[') {
                break;
            }
            if let Some((k, v)) = trimmed.split_once('=') {
                if k.trim() == "model" {
                    let cleaned = v
                        .split('#')
                        .next()
                        .unwrap_or("")
                        .trim()
                        .trim_matches('"')
                        .trim_matches('\'');
                    if !cleaned.is_empty() {
                        profile.model = cleaned.to_string();
                    }
                }
            }
        }
    }
    if let Ok(raw_auth) = fs::read_to_string(home.join("auth.json")) {
        if let Ok(val) = serde_json::from_str::<Value>(&raw_auth) {
            if let Some(toks) = val.get("tokens") {
                if let Some(acc) = toks
                    .get("account_id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                {
                    profile.creator_account_id = Some(acc.to_string());
                }
                if let Some(id_tok) = toks.get("id_token").and_then(Value::as_str) {
                    let mut parts = id_tok.split('.');
                    let _hdr = parts.next();
                    if let Some(payload_b64) = parts.next() {
                        if let Some(decoded) = base64url_decode_segment(payload_b64) {
                            if let Ok(claims) = serde_json::from_slice::<Value>(&decoded) {
                                if let Some(auth_obj) = claims.get("https://api.openai.com/auth") {
                                    if let Some(uid) = auth_obj
                                        .get("chatgpt_user_id")
                                        .and_then(Value::as_str)
                                        .filter(|s| !s.trim().is_empty())
                                    {
                                        profile.creator_user_id = Some(uid.to_string());
                                    }
                                    if profile.creator_account_id.is_none() {
                                        if let Some(aid) = auth_obj
                                            .get("chatgpt_account_id")
                                            .and_then(Value::as_str)
                                            .filter(|s| !s.trim().is_empty())
                                        {
                                            profile.creator_account_id = Some(aid.to_string());
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    profile
}

/// Read top-level `model_provider = "..."` from `<codex_home>/config.toml` (defaults to `"openai"`).
/// Ensures Codex `0.172+` `codex exec resume` NEVER fails with "Cannot change model provider on resume"
/// when the user configures a custom 3P / local / gateway provider!
pub fn detect_codex_model_provider(codex_home: Option<&Path>) -> String {
    let Some(home) = codex_home else {
        return "openai".into();
    };
    let cfg = home.join("config.toml");
    let Ok(raw) = fs::read_to_string(&cfg) else {
        return "openai".into();
    };
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if trimmed.starts_with('[') {
            // Stop at the first TOML table header — only top-level `model_provider` applies.
            break;
        }
        if let Some((k, v)) = trimmed.split_once('=') {
            if k.trim() == "model_provider" {
                let cleaned = v
                    .split('#')
                    .next()
                    .unwrap_or("")
                    .trim()
                    .trim_matches('"')
                    .trim_matches('\'');
                if !cleaned.is_empty() {
                    return cleaned.to_string();
                }
            }
        }
    }
    "openai".into()
}

pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

/// Stream-hash a file with a fixed 64 KiB buffer so huge transcripts NEVER spike RAM.
pub(crate) fn streaming_file_sha256(path: &Path) -> Result<(String, u64), std::io::Error> {
    let mut f = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 65_536];
    let mut total = 0u64;
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total += n as u64;
    }
    Ok((format!("{:x}", hasher.finalize()), total))
}

pub(crate) fn atomic_write_private(path: &Path, data: &[u8]) -> Result<(), std::io::Error> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
            #[cfg(unix)]
            {
                let mut p = fs::metadata(parent)?.permissions();
                p.set_mode(0o700);
                let _ = fs::set_permissions(parent, p);
            }
        }
    }
    let tmp_name = format!(
        ".{}.nms-tmp-{}",
        path.file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "out".into()),
        std::process::id()
    );
    let tmp_path = path.with_file_name(tmp_name);
    {
        let mut f = File::create(&tmp_path)?;
        #[cfg(unix)]
        {
            let mut p = f.metadata()?.permissions();
            p.set_mode(0o600);
            f.set_permissions(p)?;
        }
        f.write_all(data)?;
        f.sync_all()?;
    }
    fs::rename(&tmp_path, path)?;
    Ok(())
}

/// Stream-copy `0..prefix_len` bytes of `path` (inserting a trailing `\n` if needed) + `delta`
/// into an atomic temp file, hashing with SHA-256 on the fly using a fixed 64 KiB buffer so
/// multi-hundred-MB or multi-GB preserved rollouts NEVER spike RAM!
pub(crate) fn atomic_write_prefix_plus_delta(
    path: &Path,
    prefix_len: u64,
    delta: &[u8],
) -> Result<(u64, String), std::io::Error> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
            #[cfg(unix)]
            {
                let mut p = fs::metadata(parent)?.permissions();
                p.set_mode(0o700);
                let _ = fs::set_permissions(parent, p);
            }
        }
    }
    let tmp_name = format!(
        ".{}.nms-tmp-{}",
        path.file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "out".into()),
        std::process::id()
    );
    let tmp_path = path.with_file_name(tmp_name);
    let mut hasher = Sha256::new();
    let mut total_written = 0u64;
    {
        let mut out = File::create(&tmp_path)?;
        #[cfg(unix)]
        {
            let mut p = out.metadata()?.permissions();
            p.set_mode(0o600);
            out.set_permissions(p)?;
        }
        let mut last_byte: Option<u8> = None;
        if prefix_len > 0 && path.is_file() {
            let mut src = File::open(path)?.take(prefix_len);
            let mut buf = [0u8; 65_536];
            loop {
                let n = src.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                out.write_all(&buf[..n])?;
                hasher.update(&buf[..n]);
                total_written += n as u64;
                last_byte = Some(buf[n - 1]);
            }
        }
        if let Some(b) = last_byte {
            if b != b'\n' {
                out.write_all(b"\n")?;
                hasher.update(b"\n");
                total_written += 1;
            }
        }
        if !delta.is_empty() {
            out.write_all(delta)?;
            hasher.update(delta);
            total_written += delta.len() as u64;
        }
        out.sync_all()?;
    }
    fs::rename(&tmp_path, path)?;
    Ok((total_written, format!("{:x}", hasher.finalize())))
}

/// Stream-copy `src` to `dst` via a private `0o600` temp file + atomic rename in 64 KiB chunks
/// (zero full-file RAM buffer for backups and restores of multi-hundred-MiB transcripts).
pub(crate) fn atomic_copy_file_private(src: &Path, dst: &Path) -> Result<u64, std::io::Error> {
    if let Some(parent) = dst.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
            #[cfg(unix)]
            {
                let mut p = fs::metadata(parent)?.permissions();
                p.set_mode(0o700);
                let _ = fs::set_permissions(parent, p);
            }
        }
    }
    let tmp_name = format!(
        ".{}.nms-tmp-{}",
        dst.file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "bak".into()),
        std::process::id()
    );
    let tmp_path = dst.with_file_name(tmp_name);
    let mut total: u64 = 0;
    {
        let mut reader = File::open(src)?;
        let out = File::create(&tmp_path)?;
        #[cfg(unix)]
        {
            let mut p = out.metadata()?.permissions();
            p.set_mode(0o600);
            out.set_permissions(p)?;
        }
        let mut writer = std::io::BufWriter::with_capacity(65_536, out);
        let mut buf = [0u8; 65_536];
        loop {
            let n = reader.read(&mut buf)?;
            if n == 0 {
                break;
            }
            writer.write_all(&buf[..n])?;
            total += n as u64;
        }
        writer.flush()?;
        writer
            .into_inner()
            .map_err(|e| e.into_error())?
            .sync_all()?;
    }
    fs::rename(&tmp_path, dst)?;
    Ok(total)
}

/// Check if byte `prefix_len - 1` of `path` is `\n` without reading the whole file.
pub(crate) fn prefix_effective_len_with_newline(path: &Path, prefix_len: u64) -> u64 {
    if prefix_len == 0 || !path.is_file() {
        return 0;
    }
    let Ok(mut f) = File::open(path) else {
        return prefix_len;
    };
    let Ok(actual_len) = f.metadata().map(|m| m.len()) else {
        return prefix_len;
    };
    let eff = prefix_len.min(actual_len);
    if eff == 0 {
        return 0;
    }
    let mut last = [0u8; 1];
    if f.seek(SeekFrom::Start(eff - 1)).is_ok() && f.read_exact(&mut last).is_ok() {
        if last[0] == b'\n' {
            eff
        } else {
            eff + 1
        }
    } else {
        eff
    }
}

pub(crate) fn extract_content_text(val: &Value) -> String {
    match val {
        Value::String(s) => s.clone(),
        Value::Array(items) => {
            let mut parts = Vec::new();
            for item in items {
                let t = extract_content_text(item);
                if !t.is_empty() {
                    parts.push(t);
                }
            }
            parts.join("\n")
        }
        Value::Object(map) => {
            if let Some(Value::String(t)) = map.get("text") {
                return t.clone();
            }
            if let Some(c) = map.get("content") {
                return extract_content_text(c);
            }
            if let Some(Value::String(o)) = map.get("output") {
                return o.clone();
            }
            String::new()
        }
        _ => String::new(),
    }
}

pub(crate) fn normalize_rfc3339_or_now(candidate: Option<&str>, fallback_ms: i64) -> String {
    if let Some(s) = candidate {
        if rfc3339_to_epoch_ms(s).is_ok() {
            return s.to_string();
        }
    }
    epoch_ms_to_rfc3339(fallback_ms).unwrap_or_else(|_| now_rfc3339_utc())
}

/// Canonicalize a workspace directory path (resolving macOS `/tmp` -> `/private/tmp` symlinks
/// when the path exists on disk) so Claude Code, Codex, Gemini CLI, and OpenCode agree on exact roots.
pub fn canonicalize_workspace_cwd(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let p = Path::new(trimmed);
    if p.exists() {
        if let Ok(canon) = fs::canonicalize(p) {
            return canon.to_string_lossy().into_owned();
        }
    }
    trimmed.trim_end_matches('/').to_string()
}

/// Strip a Windows extended-length verbatim drive prefix (`\\?\C:\...` -> `C:\...`),
/// while preserving UNC paths (`\\?\UNC\...`) and non-Windows paths unchanged.
/// Necessary because Windows `\\?\` paths treat `/` literally instead of as a separator,
/// which breaks parsing Git `.git` `gitdir:` lines that mix `\\?\` with `/`.
fn strip_windows_verbatim_drive_prefix(raw: &str) -> &str {
    if let Some(rest) = raw.strip_prefix(r"\\?\") {
        let bytes = rest.as_bytes();
        if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
            return rest;
        }
    }
    raw
}

/// If `cwd` is a T3 Code or Codex managed git worktree (e.g. `~/.t3/worktrees/<Repo>/<branch>`
/// or `~/.codex/worktrees/<hash>/<Repo>`), resolve its `.git` pointer
/// (`gitdir: <main_repo>/.git/worktrees/<name>`) back to `<main_repo>`
/// so projected sessions land inside the user's real existing project in Codex / Claude / Antigravity
/// instead of spawning spurious `t3-<hash>` or worktree projects!
pub fn resolve_git_worktree_main_root(cwd: &str) -> String {
    let canon = canonicalize_workspace_cwd(cwd);
    if canon.is_empty() {
        return canon;
    }
    let is_managed_worktree = canon.contains("/.t3/worktrees/")
        || canon.contains("\\.t3\\worktrees\\")
        || canon.contains("/.codex/worktrees/")
        || canon.contains("\\.codex\\worktrees\\");
    if !is_managed_worktree {
        return canon;
    }
    let dot_git = Path::new(&canon).join(".git");
    if dot_git.is_file() {
        if let Ok(raw) = fs::read_to_string(&dot_git) {
            for line in raw.lines() {
                if let Some(rest) = line.trim().strip_prefix("gitdir:") {
                    let stripped = strip_windows_verbatim_drive_prefix(rest.trim());
                    let gitdir_norm = if cfg!(windows) {
                        stripped.replace('/', "\\")
                    } else {
                        stripped.to_string()
                    };
                    let gp_raw = Path::new(&gitdir_norm);
                    let gp = if gp_raw.is_absolute() {
                        gp_raw.to_path_buf()
                    } else {
                        Path::new(strip_windows_verbatim_drive_prefix(&canon)).join(gp_raw)
                    };
                    // Typical layout: `<main_repo>/.git/worktrees/<wt_name>`
                    if let Some(wt_dir) = gp.parent() {
                        if wt_dir.file_name().and_then(|n| n.to_str()) == Some("worktrees") {
                            if let Some(dot_git_dir) = wt_dir.parent() {
                                if dot_git_dir.file_name().and_then(|n| n.to_str()) == Some(".git")
                                {
                                    if let Some(main_repo) = dot_git_dir.parent() {
                                        if main_repo.is_dir() {
                                            return canonicalize_workspace_cwd(
                                                &main_repo.to_string_lossy(),
                                            );
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    canon
}

/// Normalize workspace path across managed worktrees (`~/.t3/worktrees/`, `~/.codex/worktrees/`),
/// POSIX symlinks (`~/Documents/NexusHub/...`, `~/PycharmProjects/<symlink>`), and known macOS
/// renamed-volume aliases (e.g. `/Volumes/ChatGPT/...` -> `/Volumes/NexusHub/...` when target exists)
/// so Codex & Antigravity project registries never create duplicate or empty-root projects.
pub fn normalize_workspace_alias_path(cwd: &str) -> String {
    let mut resolved = resolve_git_worktree_main_root(cwd);
    if resolved.is_empty() {
        return resolved;
    }
    if !Path::new(&resolved).exists() {
        if let Some(rest) = resolved.strip_prefix("/Volumes/ChatGPT/") {
            let candidate = PathBuf::from("/Volumes/NexusHub").join(rest);
            if candidate.exists() {
                resolved = canonicalize_workspace_cwd(&candidate.to_string_lossy());
            }
        } else if let Some(idx) = resolved.find("/Documents/ChatGPT/") {
            let rest = &resolved[idx + "/Documents/ChatGPT/".len()..];
            let candidate = PathBuf::from("/Volumes/NexusHub").join(rest);
            if candidate.exists() {
                resolved = canonicalize_workspace_cwd(&candidate.to_string_lossy());
            }
        }
    }
    resolved
}

/// Generate a deterministic RFC 9562 UUIDv7 from `(seed, ts_ms)` matching ChatGPT.app / Codex
/// `app-server` project IDs (48-bit ms timestamp + version 7 + variant 10 + deterministic hash tail).
pub fn deterministic_uuid_v7(seed: &str, ts_ms: i64) -> String {
    let digest = Sha256::digest(seed.as_bytes());
    let mut b = [0u8; 16];
    let ts = ts_ms.max(0) as u64;
    b[0] = ((ts >> 40) & 0xff) as u8;
    b[1] = ((ts >> 32) & 0xff) as u8;
    b[2] = ((ts >> 24) & 0xff) as u8;
    b[3] = ((ts >> 16) & 0xff) as u8;
    b[4] = ((ts >> 8) & 0xff) as u8;
    b[5] = (ts & 0xff) as u8;
    b[6] = (digest[0] & 0x0f) | 0x70;
    b[7] = digest[1];
    b[8] = (digest[2] & 0x3f) | 0x80;
    b[9..16].copy_from_slice(&digest[3..10]);
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7], b[8], b[9], b[10], b[11], b[12], b[13], b[14], b[15]
    )
}

/// Check whether `s` is a valid hyphenated 36-character UUID (`8-4-4-4-12` hex).
pub fn is_valid_uuid(s: &str) -> bool {
    let b = s.as_bytes();
    if b.len() != 36 {
        return false;
    }
    for (idx, ch) in b.iter().enumerate() {
        if matches!(idx, 8 | 13 | 18 | 23) {
            if *ch != b'-' {
                return false;
            }
        } else if !ch.is_ascii_hexdigit() {
            return false;
        }
    }
    true
}

/// Deterministically derive a valid RFC-4122 UUIDv4 string from `seed` (compatible with Codex `0.172+`).
pub fn deterministic_uuid_v4(seed: &str) -> String {
    let digest = Sha256::digest(seed.as_bytes());
    let mut b = [0u8; 16];
    b.copy_from_slice(&digest[..16]);
    b[6] = (b[6] & 0x0f) | 0x40; // version 4
    b[8] = (b[8] & 0x3f) | 0x80; // variant RFC 4122
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
        b[8], b[9], b[10], b[11], b[12], b[13], b[14], b[15]
    )
}

/// Pure-Rust RFC-4122 UUIDv5 (SHA-1) under `uuid.NAMESPACE_URL` (`6ba7b811-9dad-11d1-80b4-00c04fd430c8`).
/// Matches Python's `uuid.uuid5(uuid.NAMESPACE_URL, name)` bit-for-bit so Nexus Memory Live can
/// deterministically reverse-link T3 Code migrated sessions back to their original standalone UUIDs!
pub fn uuid5_namespace_url(name: &str) -> String {
    const NS_URL: [u8; 16] = [
        0x6b, 0xa7, 0xb8, 0x11, 0x9d, 0xad, 0x11, 0xd1, 0x80, 0xb4, 0x00, 0xc0, 0x4f, 0xd4, 0x30,
        0xc8,
    ];
    let mut msg = Vec::with_capacity(16 + name.len() + 72);
    msg.extend_from_slice(&NS_URL);
    msg.extend_from_slice(name.as_bytes());
    let bit_len = (msg.len() as u64).wrapping_mul(8);
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0x00);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    let mut h0: u32 = 0x6745_2301;
    let mut h1: u32 = 0xEFCD_AB89;
    let mut h2: u32 = 0x98BA_DCFE;
    let mut h3: u32 = 0x1032_5476;
    let mut h4: u32 = 0xC3D2_E1F0;

    for chunk in msg.as_chunks::<64>().0 {
        let mut w = [0u32; 80];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let (mut a, mut b, mut c, mut d, mut e) = (h0, h1, h2, h3, h4);
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A82_7999u32),
                20..=39 => (b ^ c ^ d, 0x6ED9_EBA1u32),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDCu32),
                _ => (b ^ c ^ d, 0xCA62_C1D6u32),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        h0 = h0.wrapping_add(a);
        h1 = h1.wrapping_add(b);
        h2 = h2.wrapping_add(c);
        h3 = h3.wrapping_add(d);
        h4 = h4.wrapping_add(e);
    }

    let mut b = [0u8; 16];
    b[0..4].copy_from_slice(&h0.to_be_bytes());
    b[4..8].copy_from_slice(&h1.to_be_bytes());
    b[8..12].copy_from_slice(&h2.to_be_bytes());
    b[12..16].copy_from_slice(&h3.to_be_bytes());
    b[6] = (b[6] & 0x0f) | 0x50; // version 5
    b[8] = (b[8] & 0x3f) | 0x80; // variant RFC 4122
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
        b[8], b[9], b[10], b[11], b[12], b[13], b[14], b[15]
    )
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceGuardResult {
    pub allowed: bool,
    pub expected_root: Option<String>,
    pub actual_cwd: String,
    pub reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectRecord {
    pub project_id: String,
    pub canonical_root_path: String,
    pub title: String,
    pub git_remote: Option<String>,
    pub updated_at_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SectionGroupRecord {
    pub section_id: String,
    pub name: String,
    pub source_origin: String,
    pub session_ids: Vec<String>,
    pub updated_at_ms: i64,
}

impl EventStore {
    /// Verify that an incoming runtime `cwd` is consistent with the session's recorded canonical
    /// workspace/project root (preventing accidental cross-repository projection or confusion).
    pub fn verify_session_workspace_guard(
        &self,
        session_id: &str,
        incoming_cwd: &str,
    ) -> Result<WorkspaceGuardResult, StoreError> {
        let actual = canonicalize_workspace_cwd(incoming_cwd);
        if actual.is_empty() || actual == "." {
            return Ok(WorkspaceGuardResult {
                allowed: true,
                expected_root: None,
                actual_cwd: actual,
                reason: None,
            });
        }
        let meta = self.session_metadata(session_id)?;
        let expected_raw = meta
            .as_ref()
            .and_then(|m| m.workspace_cwd.clone())
            .filter(|s| !s.trim().is_empty() && s != ".")
            .or_else(|| {
                let pid = meta.as_ref()?.project_id.as_deref()?;
                self.conn
                    .query_row(
                        "SELECT canonical_root_path FROM projects WHERE project_id = ?1",
                        [pid],
                        |r| r.get::<_, String>(0),
                    )
                    .ok()
            });
        let Some(exp_raw) = expected_raw else {
            return Ok(WorkspaceGuardResult {
                allowed: true,
                expected_root: None,
                actual_cwd: actual,
                reason: None,
            });
        };
        let expected = canonicalize_workspace_cwd(&exp_raw);
        let exp_p = Path::new(&expected);
        let act_p = Path::new(&actual);
        let allowed = expected == actual || act_p.starts_with(exp_p) || exp_p.starts_with(act_p);
        let reason = if allowed {
            None
        } else {
            Some(format!(
                "workspace root mismatch for session '{session_id}': expected '{expected}', got '{actual}'"
            ))
        };
        Ok(WorkspaceGuardResult {
            allowed,
            expected_root: Some(expected),
            actual_cwd: actual,
            reason,
        })
    }

    /// Register a canonical project workspace.
    pub fn upsert_project(
        &mut self,
        project_id: &str,
        canonical_root_path: &str,
        title: &str,
        git_remote: Option<&str>,
        now_ms: i64,
    ) -> Result<(), StoreError> {
        self.conn.execute(
            "INSERT INTO projects(project_id, canonical_root_path, title, git_remote, updated_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(project_id) DO UPDATE SET
                canonical_root_path = excluded.canonical_root_path,
                title = excluded.title,
                git_remote = COALESCE(excluded.git_remote, projects.git_remote),
                updated_at_ms = excluded.updated_at_ms",
            params![project_id, canonical_root_path, title, git_remote, now_ms],
        )?;
        Ok(())
    }

    pub fn list_projects(&self) -> Result<Vec<ProjectRecord>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT project_id, canonical_root_path, title, git_remote, updated_at_ms
             FROM projects ORDER BY project_id ASC",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(ProjectRecord {
                project_id: r.get(0)?,
                canonical_root_path: r.get(1)?,
                title: r.get(2)?,
                git_remote: r.get(3)?,
                updated_at_ms: r.get(4)?,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn list_section_groups(&self) -> Result<Vec<SectionGroupRecord>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT section_id, name, source_origin, updated_at_ms
             FROM section_groups ORDER BY section_id ASC",
        )?;
        let groups: Vec<(String, String, String, i64)> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
            .filter_map(Result::ok)
            .collect();
        let mut out = Vec::with_capacity(groups.len());
        for (sid, name, origin, upd) in groups {
            let mut mstmt = self.conn.prepare(
                "SELECT session_id FROM section_memberships WHERE section_id = ?1 ORDER BY session_id ASC",
            )?;
            let sids: Vec<String> = mstmt
                .query_map([&sid], |r| r.get::<_, String>(0))?
                .filter_map(Result::ok)
                .collect();
            out.push(SectionGroupRecord {
                section_id: sid,
                name,
                source_origin: origin,
                session_ids: sids,
                updated_at_ms: upd,
            });
        }
        Ok(out)
    }

    pub fn assign_session_project(
        &mut self,
        session_id: &str,
        project_id: &str,
        workspace_cwd: Option<&str>,
        now_ms: i64,
    ) -> Result<(), StoreError> {
        self.conn.execute(
            "UPDATE sessions
             SET project_id = ?1,
                 workspace_cwd = COALESCE(?2, workspace_cwd),
                 updated_at_ms = MAX(updated_at_ms, ?3)
             WHERE session_id = ?4",
            params![project_id, workspace_cwd, now_ms, session_id],
        )?;
        Ok(())
    }

    /// Register a sidebar Section Group and optionally link a session to it (decoupled from Project!).
    pub fn upsert_section_membership(
        &mut self,
        section_id: &str,
        section_name: &str,
        source_origin: &str,
        session_id: &str,
        source_item_key: Option<&str>,
        now_ms: i64,
    ) -> Result<(), StoreError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT INTO section_groups(section_id, name, source_origin, updated_at_ms)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(section_id) DO UPDATE SET name = excluded.name, updated_at_ms = excluded.updated_at_ms",
            params![section_id, section_name, source_origin, now_ms],
        )?;
        tx.execute(
            "INSERT INTO section_memberships(section_id, session_id, source_item_key, added_at_ms)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(section_id, session_id) DO UPDATE SET source_item_key = COALESCE(excluded.source_item_key, section_memberships.source_item_key)",
            params![section_id, session_id, source_item_key, now_ms],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn list_session_sections(
        &self,
        session_id: &str,
    ) -> Result<Vec<(String, String)>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT g.section_id, g.name
             FROM section_memberships m
             JOIN section_groups g ON g.section_id = m.section_id
             WHERE m.session_id = ?1
             ORDER BY g.section_id ASC",
        )?;
        let rows = stmt.query_map([session_id], |r| Ok((r.get(0)?, r.get(1)?)))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// Bind `(session_id, harness_id)` <-> `(native_session_id, native_locator)` in the O(1) identity map.
    pub fn bind_harness_session(
        &mut self,
        session_id: &str,
        harness_id: &str,
        native_session_id: &str,
        native_locator: &str,
        sync_mode: &str,
        now_ms: i64,
    ) -> Result<HarnessBinding, StoreError> {
        self.conn.execute(
            "INSERT INTO harness_session_bindings(
                session_id, harness_id, native_session_id, native_locator,
                ingest_byte_offset, projected_sequence, sync_mode, updated_at_ms
             ) VALUES (?1, ?2, ?3, ?4, 0, 0, ?5, ?6)
             ON CONFLICT(session_id, harness_id) DO UPDATE SET
                native_session_id = excluded.native_session_id,
                native_locator = excluded.native_locator,
                sync_mode = excluded.sync_mode,
                updated_at_ms = excluded.updated_at_ms",
            params![
                session_id,
                harness_id,
                native_session_id,
                native_locator,
                sync_mode,
                now_ms
            ],
        )?;
        self.get_binding(session_id, harness_id)?
            .ok_or_else(|| StoreError::State("binding missing after upsert".into()))
    }

    /// Resolve a canonical `session_id` from `(harness_id, native_session_id)` or fallback to `native_session_id`.
    pub fn resolve_canonical_session_id(
        &self,
        harness_id: &str,
        native_session_id: &str,
    ) -> Result<String, StoreError> {
        let found: Option<String> = self
            .conn
            .query_row(
                "SELECT session_id FROM harness_session_bindings WHERE harness_id = ?1 AND native_session_id = ?2",
                params![harness_id, native_session_id],
                |r| r.get(0),
            )
            .optional()?;
        Ok(found.unwrap_or_else(|| native_session_id.to_string()))
    }

    pub fn get_binding(
        &self,
        session_id: &str,
        harness_id: &str,
    ) -> Result<Option<HarnessBinding>, StoreError> {
        self.conn
            .query_row(
                "SELECT session_id, harness_id, native_session_id, native_locator,
                        ingest_byte_offset, projected_sequence, sync_mode, updated_at_ms
                 FROM harness_session_bindings WHERE session_id = ?1 AND harness_id = ?2",
                params![session_id, harness_id],
                |r| {
                    let off: i64 = r.get(4)?;
                    let seq: i64 = r.get(5)?;
                    Ok(HarnessBinding {
                        session_id: r.get(0)?,
                        harness_id: r.get(1)?,
                        native_session_id: r.get(2)?,
                        native_locator: r.get(3)?,
                        ingest_byte_offset: off.max(0) as u64,
                        projected_sequence: seq.max(0) as u64,
                        sync_mode: r.get(6)?,
                        updated_at_ms: r.get(7)?,
                    })
                },
            )
            .optional()
            .map_err(StoreError::from)
    }

    pub fn list_bindings(&self) -> Result<Vec<HarnessBinding>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT session_id, harness_id, native_session_id, native_locator,
                    ingest_byte_offset, projected_sequence, sync_mode, updated_at_ms
             FROM harness_session_bindings
             ORDER BY session_id ASC, harness_id ASC",
        )?;
        let rows = stmt.query_map([], |r| {
            let off: i64 = r.get(4)?;
            let seq: i64 = r.get(5)?;
            Ok(HarnessBinding {
                session_id: r.get(0)?,
                harness_id: r.get(1)?,
                native_session_id: r.get(2)?,
                native_locator: r.get(3)?,
                ingest_byte_offset: off.max(0) as u64,
                projected_sequence: seq.max(0) as u64,
                sync_mode: r.get(6)?,
                updated_at_ms: r.get(7)?,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn list_session_bindings(
        &self,
        session_id: &str,
    ) -> Result<Vec<HarnessBinding>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT session_id, harness_id, native_session_id, native_locator,
                    ingest_byte_offset, projected_sequence, sync_mode, updated_at_ms
             FROM harness_session_bindings
             WHERE session_id = ?1
             ORDER BY harness_id ASC",
        )?;
        let rows = stmt.query_map([session_id], |r| {
            let off: i64 = r.get(4)?;
            let seq: i64 = r.get(5)?;
            Ok(HarnessBinding {
                session_id: r.get(0)?,
                harness_id: r.get(1)?,
                native_session_id: r.get(2)?,
                native_locator: r.get(3)?,
                ingest_byte_offset: off.max(0) as u64,
                projected_sequence: seq.max(0) as u64,
                sync_mode: r.get(6)?,
                updated_at_ms: r.get(7)?,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// Incrementally ingest new turns from any supported Tier-1 Harness session locator!
    /// Supports JSONL (`claude-code`, `codex`, `antigravity`, `pi`, `workbuddy`, `claude-desktop-3p-{chat,cowork,code}`),
    /// JSON (`gemini-cli`, `opencode` combined & split `storage/`), and WAL SQLite (`t3code` `statev2.sqlite`).
    #[allow(clippy::too_many_arguments)]
    pub fn ingest_jsonl_delta(
        &mut self,
        session_id: &str,
        harness_id: &str,
        native_session_id: &str,
        path: &Path,
        lease_id: Option<&str>,
        now_ms: i64,
        probe: &dyn ProcessLivenessProbe,
    ) -> Result<IngestReport, StoreError> {
        match harness_id {
            "gemini-cli" | "gemini" => {
                return self.ingest_gemini_cli_session(
                    session_id,
                    native_session_id,
                    path,
                    lease_id,
                    now_ms,
                    probe,
                );
            }
            "opencode" => {
                return self.ingest_opencode_session(
                    session_id,
                    native_session_id,
                    path,
                    lease_id,
                    now_ms,
                    probe,
                );
            }
            "t3code" | "t3-code" => {
                return self.ingest_t3code_thread(
                    session_id,
                    native_session_id,
                    path,
                    lease_id,
                    now_ms,
                    probe,
                );
            }
            "antigravity" | "antigravity-acp"
                if path.extension().and_then(|e| e.to_str()) == Some("db") =>
            {
                return self.ingest_antigravity_conv_db(
                    session_id,
                    harness_id,
                    native_session_id,
                    path,
                    lease_id,
                    now_ms,
                    probe,
                );
            }
            "claude-desktop" | "claude-desktop-3p-code" => {
                return self.ingest_claude_desktop_3p_code(
                    session_id,
                    harness_id,
                    native_session_id,
                    path,
                    lease_id,
                    now_ms,
                    probe,
                );
            }
            h if crate::adapters_tier2::is_tier2_harness(h) => {
                return self.ingest_tier2_session(
                    session_id,
                    h,
                    native_session_id,
                    path,
                    lease_id,
                    now_ms,
                    probe,
                );
            }
            _ => {}
        }

        let (resolved_file, ag_conv_dir, c3p_sidecar) = match harness_id {
            "antigravity" => {
                let (cdir, tfile) = crate::adapters_tier1::resolve_antigravity_paths(path);
                (tfile, Some(cdir), None)
            }
            "claude-desktop-3p-chat" | "claude-desktop-3p-cowork" => {
                let (audit, sc) = crate::adapters_tier1::resolve_3p_local_agent_paths(path);
                (audit, None, Some(sc))
            }
            _ => (path.to_path_buf(), None, None),
        };

        let locator = resolved_file.to_string_lossy().into_owned();
        if !resolved_file.is_file() {
            return Err(StoreError::NotFound(format!(
                "transcript file missing: {locator}"
            )));
        }

        let file_len = fs::metadata(&resolved_file)?.len();

        // 1. O(1) length pre-check + streaming 64 KiB echo-loop guard (ZERO full-file RAM allocation!)
        let echo_row: Option<(String, i64, i64)> = self
            .conn
            .query_row(
                "SELECT content_sha256, projected_sequence, content_byte_len
                 FROM sync_echo_guards WHERE native_locator = ?1",
                [&locator],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        if let Some((guarded_sha, proj_seq, guarded_len)) = echo_row {
            if guarded_len == 0 || (guarded_len as u64) == file_len {
                let (stream_sha, _) = streaming_file_sha256(&resolved_file)?;
                if stream_sha == guarded_sha {
                    return Ok(IngestReport {
                        session_id: session_id.into(),
                        harness_id: harness_id.into(),
                        native_locator: locator,
                        events_appended: 0,
                        new_byte_offset: file_len,
                        head_sequence: proj_seq.max(0) as u64,
                        echo_suppressed: true,
                    });
                }
            }
        }

        let binding = match self.get_binding(session_id, harness_id)? {
            Some(b) => b,
            None => self.bind_harness_session(
                session_id,
                harness_id,
                native_session_id,
                &locator,
                "cow_mirror",
                now_ms,
            )?,
        };

        let mut start_offset = binding.ingest_byte_offset;
        if start_offset > file_len {
            start_offset = 0;
        }

        // True bounded O(delta) seek-and-tail: aligns any mid-line offset cleanly to the next `\n`,
        // caps RAM allocation per tick to `MAX_INGEST_DELTA_BYTES` (16 MiB) so GB-scale rollouts
        // NEVER OOM or freeze `nmsd`, and defers any incomplete trailing line without `\n`.
        let (effective_start, delta_bytes, new_offset) = if file_len > start_offset {
            read_tail_chunk_from_offset(&resolved_file, start_offset, MAX_INGEST_DELTA_BYTES)?
        } else {
            (start_offset, Vec::new(), start_offset)
        };

        if delta_bytes.is_empty() {
            if new_offset > start_offset {
                // Advanced past a corrupted mid-line fragment or >16 MiB single-line blob so
                // future ticks never re-read or wedge on it.
                let _ = self.conn.execute(
                    "UPDATE harness_session_bindings
                     SET native_locator = ?1,
                         ingest_byte_offset = ?2,
                         updated_at_ms = ?3
                     WHERE session_id = ?4 AND harness_id = ?5",
                    params![&locator, new_offset as i64, now_ms, session_id, harness_id],
                );
            }
            let head_seq = self.session_head_sequence(session_id)?;
            return Ok(IngestReport {
                session_id: session_id.into(),
                harness_id: harness_id.into(),
                native_locator: locator,
                events_appended: 0,
                new_byte_offset: new_offset,
                head_sequence: head_seq,
                echo_suppressed: false,
            });
        }

        let complete_slice = &delta_bytes[..];
        let start_offset_usize = effective_start as usize;

        let drafts = match harness_id {
            "claude-code" => parse_claude_code_lines_tolerant(
                session_id,
                complete_slice,
                start_offset_usize,
                now_ms,
            ),
            "codex" | "codex-cli" | "codex-app" => {
                parse_codex_lines_tolerant(session_id, complete_slice, start_offset_usize, now_ms)
            }
            "antigravity" => crate::adapters_tier1::parse_antigravity_lines(
                session_id,
                ag_conv_dir.as_deref().unwrap_or(&resolved_file),
                native_session_id,
                complete_slice,
                start_offset_usize,
                now_ms,
            )?,
            "pi" => crate::adapters_tier1::parse_pi_lines(
                session_id,
                complete_slice,
                start_offset_usize,
                now_ms,
            )?,
            "workbuddy" => crate::adapters_tier1::parse_workbuddy_lines(
                session_id,
                &resolved_file,
                native_session_id,
                complete_slice,
                start_offset_usize,
                now_ms,
            )?,
            "claude-desktop-3p-chat" | "claude-desktop-3p-cowork" => {
                crate::adapters_tier1::parse_3p_local_agent_lines(
                    session_id,
                    harness_id,
                    &resolved_file,
                    c3p_sidecar.as_deref().unwrap_or(&resolved_file),
                    complete_slice,
                    start_offset_usize,
                    now_ms,
                )?
            }
            other => {
                return Err(StoreError::State(format!(
                    "unsupported incremental harness: {other}"
                )));
            }
        };

        let _ = allocate_next_fencing_token;
        self.commit_ingested_drafts(
            session_id,
            harness_id,
            native_session_id,
            &locator,
            new_offset,
            drafts,
            lease_id,
            now_ms,
            probe,
        )
    }

    /// Unified projection dispatcher across all Tier-1 Harnesses & Claude Desktop 3P lanes!
    #[allow(clippy::too_many_arguments)]
    pub fn project_harness_session(
        &mut self,
        session_id: &str,
        target_harness: &str,
        native_session_id: &str,
        target_path: &Path,
        extra_home: Option<&Path>,
        cwd: &str,
        now_ms: i64,
    ) -> Result<ProjectionReport, StoreError> {
        match target_harness {
            "claude-code" => {
                self.project_to_claude_code(session_id, native_session_id, target_path, cwd, now_ms)
            }
            "codex" | "codex-cli" | "codex-app" => self.project_to_codex(
                session_id,
                native_session_id,
                target_path,
                extra_home,
                cwd,
                now_ms,
            ),
            "antigravity" => {
                self.project_to_antigravity(session_id, native_session_id, target_path, cwd, now_ms)
            }
            "antigravity-acp" => Err(StoreError::State(
                "antigravity-acp is a strict read-only ingest source; never write into ~/.t3/userdata/".into(),
            )),
            "pi" => self.project_to_pi(session_id, native_session_id, target_path, cwd, now_ms),
            "gemini-cli" | "gemini" => self.project_to_gemini_cli(
                session_id,
                native_session_id,
                target_path,
                extra_home,
                cwd,
                now_ms,
            ),
            "opencode" => {
                self.project_to_opencode(session_id, native_session_id, target_path, cwd, now_ms)
            }
            "workbuddy" => self.project_to_workbuddy(
                session_id,
                native_session_id,
                target_path,
                extra_home,
                cwd,
                now_ms,
            ),
            "t3code" | "t3-code" => {
                self.project_to_t3code(session_id, native_session_id, target_path, cwd, now_ms)
            }
            "claude-desktop-3p-chat" | "claude-desktop-3p-cowork" => self
                .project_to_claude_desktop_3p_local_agent(
                    session_id,
                    target_harness,
                    native_session_id,
                    target_path,
                    cwd,
                    now_ms,
                ),
            "claude-desktop" | "claude-desktop-3p-code" => self.project_to_claude_desktop_code(
                session_id,
                target_harness,
                native_session_id,
                target_path,
                extra_home,
                cwd,
                now_ms,
            ),
            h if crate::adapters_tier2::is_tier2_harness(h) => self.project_tier2_session(
                session_id,
                h,
                native_session_id,
                target_path,
                cwd,
                now_ms,
            ),
            other => Err(StoreError::State(format!(
                "unsupported projection target: {other}"
            ))),
        }
    }

    /// Project a canonical session into a gateway-safe Claude Code CLI `.jsonl` transcript file,
    /// recording the echo-suppression guard so file watchers never re-ingest projected bytes!
    pub fn project_to_claude_code(
        &mut self,
        session_id: &str,
        native_session_id: &str,
        target_path: &Path,
        cwd: &str,
        now_ms: i64,
    ) -> Result<ProjectionReport, StoreError> {
        #[derive(Serialize, Deserialize)]
        struct ClaudeCodeIncCursor {
            last_seq: u64,
            content_end_byte: u64,
            total_file_len: u64,
            last_uuid: Option<String>,
            last_role: String,
            seq_idx: usize,
        }
        let head_seq = self.session_head_sequence(session_id)?;
        let title = self
            .session_title(session_id)?
            .unwrap_or_else(|| session_id.into());
        let inc_key = format!("inc:cc:{}", target_path.display());

        // Fast O(delta) incremental append path: loads ONLY events after `inc.last_seq` (4 KB
        // instead of 21 MB!) and appends directly onto the existing `.jsonl` when no role merge
        // with the prior record is needed!
        let inc_fast: Option<(ClaudeCodeIncCursor, Vec<SessionEvent>)> = self
            .get_coordinator_meta_text(&inc_key)?
            .and_then(|raw| serde_json::from_str::<ClaudeCodeIncCursor>(&raw).ok())
            .filter(|inc| {
                inc.last_seq > 0
                    && inc.last_seq < head_seq
                    && target_path.is_file()
                    && fs::metadata(target_path)
                        .map(|m| m.len() == inc.total_file_len && m.len() >= inc.content_end_byte)
                        .unwrap_or(false)
            })
            .and_then(|inc| {
                let delta = self.list_session_since(session_id, inc.last_seq).ok()?;
                let first_raw_role = delta.iter().find_map(|e| {
                    if e.event_type != "message.appended" {
                        return None;
                    }
                    e.payload.get("role").and_then(Value::as_str)
                });
                // P2-4: if delta begins with an orphan `tool_result` while `inc.last_role == "assistant"`,
                // full render injects a synthetic `assistant` tool_use before it -> fall back to full render!
                if first_raw_role == Some("tool_result") && inc.last_role == "assistant" {
                    return None;
                }
                let first_role = match first_raw_role {
                    Some("user" | "tool_result") => Some("user"),
                    Some("assistant" | "thinking" | "tool_call") => Some("assistant"),
                    _ => None,
                };
                match first_role {
                    Some(r) if r != inc.last_role.as_str() => Some((inc, delta)),
                    None => Some((inc, delta)),
                    _ => None,
                }
            });

        // Non-destructive in-place continuation watermark for pre-existing native Claude Code
        // `.jsonl` files (preserves 100% of original native `thinking`/`tool_use`/`api-request`
        // bytes verbatim and appends only continuation turns chained onto `last_uuid`!).
        #[derive(Serialize, Deserialize)]
        struct ClaudeCodePreserveBase {
            base_byte_len: u64,
            last_uuid: Option<String>,
            base_canonical_seq: u64,
        }
        let preserve_key = format!("preserve:cc:{}", target_path.display());
        let (preserve_base, render_events, mut parent_uuid, mut seq_idx, inc_append_offset): (
            Option<ClaudeCodePreserveBase>,
            Vec<SessionEvent>,
            Option<String>,
            usize,
            Option<u64>,
        ) = if let Some((inc, delta)) = inc_fast {
            (
                None,
                delta,
                inc.last_uuid,
                inc.seq_idx,
                Some(inc.content_end_byte),
            )
        } else {
            let events = self.list_session_unchecked_fast(session_id)?;
            let pb: Option<ClaudeCodePreserveBase> =
                match self.get_coordinator_meta_text(&preserve_key)? {
                    Some(raw) if raw == "none" => None,
                    Some(raw) => serde_json::from_str::<ClaudeCodePreserveBase>(&raw).ok(),
                    None => {
                        let mut detected: Option<ClaudeCodePreserveBase> = None;
                        if target_path.is_file() {
                            if let Ok(meta) = fs::metadata(target_path) {
                                let file_len = meta.len();
                                if file_len > 0 {
                                    let mut last_uuid: Option<String> = None;
                                    if let Ok(f) = File::open(target_path) {
                                        use std::io::{BufRead, BufReader};
                                        for ln in BufReader::new(f).lines().map_while(Result::ok) {
                                            let t = ln.trim();
                                            if t.is_empty() {
                                                continue;
                                            }
                                            if let Ok(v) = serde_json::from_str::<Value>(t) {
                                                if let Some(u) = v
                                                    .get("uuid")
                                                    .and_then(Value::as_str)
                                                    .filter(|s| !s.trim().is_empty())
                                                {
                                                    last_uuid = Some(u.to_string());
                                                }
                                            }
                                        }
                                    }
                                    let base_seq = self
                                        .get_binding(session_id, "claude-code")?
                                        .map(|b| b.projected_sequence)
                                        .unwrap_or(0);
                                    detected = Some(ClaudeCodePreserveBase {
                                        base_byte_len: file_len,
                                        last_uuid,
                                        base_canonical_seq: base_seq,
                                    });
                                }
                            }
                        }
                        if let Some(ref b) = detected {
                            if let Ok(enc) = serde_json::to_string(b) {
                                let _ = self.set_coordinator_meta_text(&preserve_key, &enc);
                            }
                        } else {
                            let _ = self.set_coordinator_meta_text(&preserve_key, "none");
                        }
                        detected
                    }
                };
            let re: Vec<SessionEvent> = if let Some(ref base) = pb {
                events
                    .into_iter()
                    .filter(|e| e.sequence > base.base_canonical_seq)
                    .collect()
            } else {
                events
            };
            let pu = pb.as_ref().and_then(|b| b.last_uuid.clone());
            (pb, re, pu, 0usize, None)
        };

        // Full-fidelity chronological Claude Code projection: preserves exact turn order for
        // `user`, `thinking`, `assistant` (text + Markdown), `tool_use`, and `tool_result`
        // (including unpaired calls/results!) while maintaining Anthropic's strict role alternation
        // and `tool_use` -> `tool_result` adjacency so Claude Code / Desktop can resume seamlessly!
        let (_, merged_count) = coalesce_turns_from_events(&render_events);
        let mut results_by_cid: HashMap<String, Vec<&SessionEvent>> = HashMap::new();
        for ev in &render_events {
            if ev.event_type == "message.appended"
                && ev.payload.get("role").and_then(Value::as_str) == Some("tool_result")
            {
                if let Some(cid) = ev.payload.get("call_id").and_then(Value::as_str) {
                    if !cid.is_empty() {
                        results_by_cid.entry(cid.to_string()).or_default().push(ev);
                    }
                }
            }
        }
        let mut consumed_result_seqs: HashSet<u64> = HashSet::new();
        let mut lines: Vec<String> = Vec::new();
        let id_pfx = if preserve_base.is_some() || inc_append_offset.is_some() {
            "cc-cont"
        } else {
            "cc"
        };

        let mut pending_asst_blocks: Vec<Value> = Vec::new();
        let mut pending_tool_results: Vec<Value> = Vec::new();
        let mut pending_asst_ts: Option<String> = None;
        let mut pending_tr_ts: Option<String> = None;
        let mut last_emitted_role: Option<&'static str> = None;

        let flush_assistant =
            |lines: &mut Vec<String>,
             parent_uuid: &mut Option<String>,
             seq_idx: &mut usize,
             pending_asst_blocks: &mut Vec<Value>,
             pending_tool_results: &mut Vec<Value>,
             pending_asst_ts: &mut Option<String>,
             pending_tr_ts: &mut Option<String>,
             last_emitted_role: &mut Option<&'static str>| {
                if pending_asst_blocks.is_empty() && pending_tool_results.is_empty() {
                    return;
                }
                let asst_ts = pending_asst_ts.take().unwrap_or_else(|| {
                    epoch_ms_to_rfc3339(now_ms).unwrap_or_else(|_| now_rfc3339_utc())
                });
                let blocks = std::mem::take(pending_asst_blocks);
                let tr_blocks = std::mem::take(pending_tool_results);
                let tr_ts = pending_tr_ts.take().unwrap_or_else(|| asst_ts.clone());

                if !blocks.is_empty() {
                    let has_tool_use = blocks
                        .iter()
                        .any(|b| b.get("type").and_then(Value::as_str) == Some("tool_use"));
                    let stop_reason = if has_tool_use { "tool_use" } else { "end_turn" };
                    let merged_prev = if *last_emitted_role == Some("assistant") {
                        if let Some(last_str) = lines.last_mut() {
                            if let Ok(mut last_val) = serde_json::from_str::<Value>(last_str) {
                                if let Some(arr) = last_val
                                    .pointer_mut("/message/content")
                                    .and_then(Value::as_array_mut)
                                {
                                    arr.extend(blocks.clone());
                                    if has_tool_use {
                                        if let Some(mobj) = last_val
                                            .get_mut("message")
                                            .and_then(Value::as_object_mut)
                                        {
                                            mobj.insert(
                                                "stop_reason".into(),
                                                Value::String("tool_use".into()),
                                            );
                                        }
                                    }
                                    *last_str = serde_json::to_string(&last_val).unwrap();
                                    true
                                } else {
                                    false
                                }
                            } else {
                                false
                            }
                        } else {
                            false
                        }
                    } else {
                        false
                    };
                    if !merged_prev {
                        *seq_idx += 1;
                        let rec_uuid = deterministic_uuid_v4(&format!(
                            "{id_pfx}-turn:{native_session_id}:{}",
                            *seq_idx
                        ));
                        lines.push(
                            serde_json::to_string(&json!({
                                "parentUuid": *parent_uuid,
                                "isSidechain": false,
                                "userType": "external",
                                "cwd": cwd,
                                "sessionId": native_session_id,
                                "version": "2.1.335",
                                "gitBranch": "",
                                "uuid": rec_uuid,
                                "timestamp": asst_ts,
                                "type": "assistant",
                                "message": {
                                    "id": format!("msg_nexus_{}_{}", native_session_id, *seq_idx),
                                    "type": "message",
                                    "role": "assistant",
                                    "model": "claude-sonnet-4-5",
                                    "content": blocks,
                                    "stop_reason": stop_reason,
                                    "stop_sequence": Value::Null,
                                    "usage": {
                                        "input_tokens": 0,
                                        "cache_creation_input_tokens": 0,
                                        "cache_read_input_tokens": 0,
                                        "output_tokens": 0
                                    }
                                }
                            }))
                            .unwrap(),
                        );
                        *parent_uuid = Some(rec_uuid);
                        *last_emitted_role = Some("assistant");
                    }
                }

                if !tr_blocks.is_empty() {
                    let merged_tr = if *last_emitted_role == Some("user") {
                        if let Some(last_str) = lines.last_mut() {
                            if let Ok(mut last_val) = serde_json::from_str::<Value>(last_str) {
                                if let Some(mobj) =
                                    last_val.get_mut("message").and_then(Value::as_object_mut)
                                {
                                    match mobj.get_mut("content") {
                                        Some(Value::Array(arr)) => {
                                            arr.extend(tr_blocks.iter().cloned());
                                            *last_str = serde_json::to_string(&last_val).unwrap();
                                            true
                                        }
                                        Some(Value::String(prev_s)) => {
                                            let mut arr = vec![
                                                json!({"type": "text", "text": prev_s.clone()}),
                                            ];
                                            arr.extend(tr_blocks.iter().cloned());
                                            mobj.insert("content".into(), Value::Array(arr));
                                            *last_str = serde_json::to_string(&last_val).unwrap();
                                            true
                                        }
                                        _ => false,
                                    }
                                } else {
                                    false
                                }
                            } else {
                                false
                            }
                        } else {
                            false
                        }
                    } else {
                        false
                    };
                    if !merged_tr {
                        *seq_idx += 1;
                        let tr_uuid = deterministic_uuid_v4(&format!(
                            "{id_pfx}-toolres:{native_session_id}:{}",
                            *seq_idx
                        ));
                        lines.push(
                            serde_json::to_string(&json!({
                                "parentUuid": *parent_uuid,
                                "isSidechain": false,
                                "userType": "external",
                                "cwd": cwd,
                                "sessionId": native_session_id,
                                "version": "2.1.335",
                                "gitBranch": "",
                                "uuid": tr_uuid,
                                "timestamp": tr_ts,
                                "type": "user",
                                "message": {
                                    "role": "user",
                                    "content": tr_blocks
                                }
                            }))
                            .unwrap(),
                        );
                        *parent_uuid = Some(tr_uuid);
                        *last_emitted_role = Some("user");
                    }
                }
            };

        for ev in &render_events {
            if ev.event_type != "message.appended" {
                continue;
            }
            let role = ev.payload.get("role").and_then(Value::as_str).unwrap_or("");
            match role {
                "user" => {
                    let txt = ev.payload.get("text").and_then(Value::as_str).unwrap_or("");
                    if txt.trim().is_empty() {
                        continue;
                    }
                    flush_assistant(
                        &mut lines,
                        &mut parent_uuid,
                        &mut seq_idx,
                        &mut pending_asst_blocks,
                        &mut pending_tool_results,
                        &mut pending_asst_ts,
                        &mut pending_tr_ts,
                        &mut last_emitted_role,
                    );
                    let merged_user = if last_emitted_role == Some("user") {
                        if let Some(last_str) = lines.last_mut() {
                            if let Ok(mut last_val) = serde_json::from_str::<Value>(last_str) {
                                if let Some(mobj) =
                                    last_val.get_mut("message").and_then(Value::as_object_mut)
                                {
                                    match mobj.get_mut("content") {
                                        Some(Value::String(prev_txt)) => {
                                            let combined = format!("{prev_txt}\n\n{txt}");
                                            mobj.insert("content".into(), Value::String(combined));
                                            *last_str = serde_json::to_string(&last_val).unwrap();
                                            true
                                        }
                                        Some(Value::Array(arr)) => {
                                            arr.push(json!({"type": "text", "text": txt}));
                                            *last_str = serde_json::to_string(&last_val).unwrap();
                                            true
                                        }
                                        _ => false,
                                    }
                                } else {
                                    false
                                }
                            } else {
                                false
                            }
                        } else {
                            false
                        }
                    } else {
                        false
                    };
                    if !merged_user {
                        seq_idx += 1;
                        let rec_uuid = deterministic_uuid_v4(&format!(
                            "{id_pfx}-turn:{native_session_id}:{seq_idx}"
                        ));
                        lines.push(
                            serde_json::to_string(&json!({
                                "parentUuid": parent_uuid,
                                "isSidechain": false,
                                "userType": "external",
                                "cwd": cwd,
                                "sessionId": native_session_id,
                                "version": "2.1.335",
                                "gitBranch": "",
                                "uuid": rec_uuid,
                                "timestamp": ev.recorded_at,
                                "type": "user",
                                "message": {
                                    "role": "user",
                                    "content": txt
                                }
                            }))
                            .unwrap(),
                        );
                        parent_uuid = Some(rec_uuid);
                        last_emitted_role = Some("user");
                    }
                }
                "thinking" => {
                    let txt = ev.payload.get("text").and_then(Value::as_str).unwrap_or("");
                    if txt.trim().is_empty() {
                        continue;
                    }
                    if !pending_tool_results.is_empty() {
                        flush_assistant(
                            &mut lines,
                            &mut parent_uuid,
                            &mut seq_idx,
                            &mut pending_asst_blocks,
                            &mut pending_tool_results,
                            &mut pending_asst_ts,
                            &mut pending_tr_ts,
                            &mut last_emitted_role,
                        );
                    }
                    if pending_asst_ts.is_none() {
                        pending_asst_ts = Some(ev.recorded_at.clone());
                    }
                    pending_asst_blocks.push(json!({
                        "type": "thinking",
                        "thinking": txt
                    }));
                }
                "assistant" => {
                    let txt = ev.payload.get("text").and_then(Value::as_str).unwrap_or("");
                    if txt.trim().is_empty() {
                        continue;
                    }
                    if !pending_tool_results.is_empty() {
                        flush_assistant(
                            &mut lines,
                            &mut parent_uuid,
                            &mut seq_idx,
                            &mut pending_asst_blocks,
                            &mut pending_tool_results,
                            &mut pending_asst_ts,
                            &mut pending_tr_ts,
                            &mut last_emitted_role,
                        );
                    }
                    if pending_asst_ts.is_none() {
                        pending_asst_ts = Some(ev.recorded_at.clone());
                    }
                    pending_asst_blocks.push(json!({
                        "type": "text",
                        "text": txt
                    }));
                }
                "tool_call" => {
                    let cid = ev
                        .payload
                        .get("call_id")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(ToString::to_string)
                        .unwrap_or_else(|| format!("toolu_nexus_{}", ev.sequence));
                    let name = ev
                        .payload
                        .get("tool_name")
                        .and_then(Value::as_str)
                        .unwrap_or("tool");
                    let args_raw = ev
                        .payload
                        .get("arguments_json")
                        .and_then(Value::as_str)
                        .unwrap_or("{}");
                    let input_val: Value = serde_json::from_str(args_raw)
                        .unwrap_or_else(|_| json!({ "raw": args_raw }));
                    if pending_asst_ts.is_none() {
                        pending_asst_ts = Some(ev.recorded_at.clone());
                    }
                    pending_asst_blocks.push(json!({
                        "type": "tool_use",
                        "id": cid,
                        "name": name,
                        "input": input_val
                    }));
                    let matched = results_by_cid.get(&cid).and_then(|v| {
                        v.iter()
                            .copied()
                            .find(|r| !consumed_result_seqs.contains(&r.sequence))
                    });
                    let (out_txt, is_err, r_ts) = if let Some(res_ev) = matched {
                        consumed_result_seqs.insert(res_ev.sequence);
                        (
                            res_ev
                                .payload
                                .get("text")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string(),
                            res_ev
                                .payload
                                .get("is_error")
                                .and_then(Value::as_bool)
                                .unwrap_or(false),
                            res_ev.recorded_at.clone(),
                        )
                    } else {
                        (String::new(), false, ev.recorded_at.clone())
                    };
                    pending_tr_ts = Some(r_ts);
                    let mut tr_obj = json!({
                        "type": "tool_result",
                        "tool_use_id": cid,
                        "content": out_txt
                    });
                    if is_err {
                        if let Some(m) = tr_obj.as_object_mut() {
                            m.insert("is_error".into(), Value::Bool(true));
                        }
                    }
                    pending_tool_results.push(tr_obj);
                }
                "tool_result" => {
                    if consumed_result_seqs.contains(&ev.sequence) {
                        continue;
                    }
                    consumed_result_seqs.insert(ev.sequence);
                    let cid = ev
                        .payload
                        .get("call_id")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(ToString::to_string)
                        .unwrap_or_else(|| format!("toolu_res_{}", ev.sequence));
                    let name = ev
                        .payload
                        .get("tool_name")
                        .and_then(Value::as_str)
                        .unwrap_or("tool");
                    let out_txt = ev.payload.get("text").and_then(Value::as_str).unwrap_or("");
                    let is_err = ev
                        .payload
                        .get("is_error")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    if pending_asst_ts.is_none() {
                        pending_asst_ts = Some(ev.recorded_at.clone());
                    }
                    pending_asst_blocks.push(json!({
                        "type": "tool_use",
                        "id": cid,
                        "name": name,
                        "input": {}
                    }));
                    pending_tr_ts = Some(ev.recorded_at.clone());
                    let mut tr_obj = json!({
                        "type": "tool_result",
                        "tool_use_id": cid,
                        "content": out_txt
                    });
                    if is_err {
                        if let Some(m) = tr_obj.as_object_mut() {
                            m.insert("is_error".into(), Value::Bool(true));
                        }
                    }
                    pending_tool_results.push(tr_obj);
                }
                _ => {}
            }
        }
        flush_assistant(
            &mut lines,
            &mut parent_uuid,
            &mut seq_idx,
            &mut pending_asst_blocks,
            &mut pending_tool_results,
            &mut pending_asst_ts,
            &mut pending_tr_ts,
            &mut last_emitted_role,
        );

        let mut content_delta_bytes = if lines.is_empty() {
            Vec::new()
        } else {
            let mut b = lines.join("\n").into_bytes();
            b.push(b'\n');
            b
        };
        let title_line = serde_json::to_string(&json!({
            "type": "custom-title",
            "customTitle": title,
            "sessionId": native_session_id
        }))
        .unwrap();
        let content_delta_len = content_delta_bytes.len() as u64;
        content_delta_bytes.extend_from_slice(title_line.as_bytes());
        content_delta_bytes.push(b'\n');

        let (written_bytes_u64, digest, new_content_end_byte) = if let Some(append_off) =
            inc_append_offset
        {
            let mut f = fs::OpenOptions::new().write(true).open(target_path)?;
            f.set_len(append_off)?;
            f.seek(SeekFrom::Start(append_off))?;
            f.write_all(&content_delta_bytes)?;
            f.sync_all()?;
            drop(f);
            let (d, total_len) = streaming_file_sha256(target_path)?;
            (total_len, d, append_off + content_delta_len)
        } else if let Some(ref base) = preserve_base {
            if base.base_byte_len > 0 && target_path.is_file() {
                self.maybe_record_initial_backup_once(target_path, now_ms);
                let eff_prefix = prefix_effective_len_with_newline(target_path, base.base_byte_len);
                let (total_len, d) = atomic_write_prefix_plus_delta(
                    target_path,
                    base.base_byte_len,
                    &content_delta_bytes,
                )?;
                (total_len, d, eff_prefix + content_delta_len)
            } else {
                self.maybe_record_initial_backup_once(target_path, now_ms);
                atomic_write_private(target_path, &content_delta_bytes)?;
                let len = content_delta_bytes.len() as u64;
                (len, sha256_hex(&content_delta_bytes), content_delta_len)
            }
        } else {
            self.maybe_record_initial_backup_once(target_path, now_ms);
            atomic_write_private(target_path, &content_delta_bytes)?;
            let len = content_delta_bytes.len() as u64;
            (len, sha256_hex(&content_delta_bytes), content_delta_len)
        };
        if let Some(last_role) = last_emitted_role {
            let inc_cur = ClaudeCodeIncCursor {
                last_seq: head_seq,
                content_end_byte: new_content_end_byte,
                total_file_len: written_bytes_u64,
                last_uuid: parent_uuid,
                last_role: last_role.to_string(),
                seq_idx,
            };
            if let Ok(enc) = serde_json::to_string(&inc_cur) {
                let _ = self.set_coordinator_meta_text(&inc_key, &enc);
            }
        }
        let locator = target_path.to_string_lossy().into_owned();

        self.record_projection_state(
            session_id,
            "claude-code",
            native_session_id,
            &locator,
            written_bytes_u64,
            head_seq,
            &digest,
            now_ms,
        )?;

        Ok(ProjectionReport {
            session_id: session_id.into(),
            target_harness: "claude-code".into(),
            native_locator: locator,
            projected_sequence: head_seq,
            written_bytes: written_bytes_u64 as usize,
            content_sha256: digest,
            merged_consecutive_turns: merged_count,
        })
    }

    /// Project a canonical session into a `codex 0.154+`-compatible rollout `.jsonl` file
    /// (valid `session_meta` Rust enums + strictly paired `call_id` tool calls + lossless `session_index.jsonl` merge).
    pub fn project_to_codex(
        &mut self,
        session_id: &str,
        native_thread_id: &str,
        target_rollout_path: &Path,
        codex_home: Option<&Path>,
        cwd: &str,
        now_ms: i64,
    ) -> Result<ProjectionReport, StoreError> {
        #[derive(Serialize, Deserialize)]
        struct CodexIncCursor {
            last_seq: u64,
            file_len: u64,
            next_ordinal: i64,
            next_turn_idx: usize,
            rollout_path: String,
            rollout_exists: bool,
            created_ms: i64,
            first_user_msg: String,
        }
        let head_seq = self.session_head_sequence(session_id)?;
        let title = self
            .session_title(session_id)?
            .unwrap_or_else(|| session_id.into());
        let now_iso = epoch_ms_to_rfc3339(now_ms).unwrap_or_else(|_| now_rfc3339_utc());
        let canon_cwd = canonicalize_workspace_cwd(cwd);
        let effective_cwd = if canon_cwd.is_empty() {
            cwd.to_string()
        } else {
            canon_cwd
        };
        let target_rollout_str = target_rollout_path.to_string_lossy().into_owned();
        let inc_key = format!("inc:codex:{native_thread_id}");

        let inc_fast: Option<(CodexIncCursor, Vec<SessionEvent>)> = self
            .get_coordinator_meta_text(&inc_key)?
            .and_then(|raw| serde_json::from_str::<CodexIncCursor>(&raw).ok())
            .filter(|inc| {
                inc.last_seq > 0
                    && inc.last_seq < head_seq
                    && inc.rollout_path == target_rollout_str
                    && (!inc.rollout_exists
                        || (target_rollout_path.is_file()
                            && fs::metadata(target_rollout_path)
                                .map(|m| m.len() == inc.file_len)
                                .unwrap_or(false)))
            })
            .and_then(|inc| {
                let delta = self.list_session_since(session_id, inc.last_seq).ok()?;
                Some((inc, delta))
            });

        // Non-destructive in-place continuation watermark for pre-existing native Codex sessions
        // (`thread_history_1.sqlite` rows and/or `.jsonl` rollout on disk): preserves 100% of
        // original native turns, ordinals, and rollout bytes verbatim and appends only new
        // continuation turns at `ordinal >= base_next_ordinal`!
        #[derive(Serialize, Deserialize)]
        struct CodexPreserveBase {
            base_max_ordinal: i64,
            base_next_ordinal: i64,
            base_next_byte_offset: i64,
            base_file_len: u64,
            rollout_existed: bool,
            base_canonical_seq: u64,
        }
        let preserve_key = format!("preserve:codex:{native_thread_id}");
        let (preserve_base, render_events, first_user_msg, created_ms, inc_cursor_opt): (
            Option<CodexPreserveBase>,
            Vec<SessionEvent>,
            String,
            i64,
            Option<CodexIncCursor>,
        ) = if let Some((inc, delta)) = inc_fast {
            let fmsg = inc.first_user_msg.clone();
            let cms = inc.created_ms;
            (None, delta, fmsg, cms, Some(inc))
        } else {
            let events = self.list_session_unchecked_fast(session_id)?;
            let fmsg = events
                .iter()
                .find(|e| {
                    e.event_type == "message.appended"
                        && e.payload.get("role").and_then(Value::as_str) == Some("user")
                })
                .and_then(|e| e.payload.get("text").and_then(Value::as_str))
                .unwrap_or("")
                .to_string();
            let cms = events
                .first()
                .and_then(|e| rfc3339_to_epoch_ms(&e.recorded_at).ok())
                .unwrap_or(now_ms);
            let pb: Option<CodexPreserveBase> = match self
                .get_coordinator_meta_text(&preserve_key)?
            {
                Some(raw) if raw == "none" => None,
                Some(raw) => serde_json::from_str::<CodexPreserveBase>(&raw).ok(),
                None => {
                    let mut detected: Option<CodexPreserveBase> = None;
                    let rollout_existed = target_rollout_path.is_file();
                    let base_file_len = if rollout_existed {
                        fs::metadata(target_rollout_path)
                            .map(|m| m.len())
                            .unwrap_or(0)
                    } else {
                        0
                    };
                    let mut hist_max_ord: i64 = -1;
                    let mut hist_next_ord: i64 = 0;
                    let mut hist_next_byte: i64 = 0;
                    let mut has_hist_rows = false;
                    if let Some(chome) = codex_home {
                        let hist_db = chome.join("thread_history_1.sqlite");
                        if hist_db.is_file() {
                            if let Ok(ro) = rusqlite::Connection::open_with_flags(
                                &hist_db,
                                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY
                                    | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
                            ) {
                                let _ = ro.busy_timeout(std::time::Duration::from_millis(500));
                                let turns_max: i64 = ro
                                    .query_row(
                                        "SELECT COALESCE(MAX(rollout_end_ordinal), -1) FROM thread_turns WHERE thread_id = ?1",
                                        [native_thread_id],
                                        |r| r.get(0),
                                    )
                                    .unwrap_or(-1);
                                let items_max: i64 = ro
                                    .query_row(
                                        "SELECT COALESCE(MAX(rollout_ordinal), -1) FROM thread_items WHERE thread_id = ?1",
                                        [native_thread_id],
                                        |r| r.get(0),
                                    )
                                    .unwrap_or(-1);
                                if turns_max >= 0 || items_max >= 0 {
                                    has_hist_rows = true;
                                    hist_max_ord = turns_max.max(items_max);
                                }
                                if let Ok(Some((nb, no))) = ro
                                    .query_row::<(i64, i64), _, _>(
                                        "SELECT next_rollout_byte_offset, next_rollout_ordinal
                                         FROM thread_history_projection_state WHERE thread_id = ?1",
                                        [native_thread_id],
                                        |r| Ok((r.get(0)?, r.get(1)?)),
                                    )
                                    .optional()
                                {
                                    if no > 0 || nb > 0 {
                                        has_hist_rows = true;
                                        hist_next_byte = nb;
                                        hist_next_ord = no;
                                        hist_max_ord = hist_max_ord.max(no - 1);
                                    }
                                }
                            }
                        }
                    }
                    if has_hist_rows || (rollout_existed && base_file_len > 0) {
                        let (eff_max_ord, eff_next_ord, eff_next_byte) = if has_hist_rows {
                            let no = hist_next_ord.max(hist_max_ord + 1);
                            let nb = if rollout_existed && base_file_len > 0 {
                                hist_next_byte.max(base_file_len as i64)
                            } else {
                                hist_next_byte
                            };
                            (hist_max_ord, no, nb)
                        } else {
                            let line_cnt: i64 = File::open(target_rollout_path)
                                .map(|f| {
                                    use std::io::{BufRead, BufReader};
                                    BufReader::new(f)
                                        .lines()
                                        .map_while(Result::ok)
                                        .filter(|l| !l.trim().is_empty())
                                        .count() as i64
                                })
                                .unwrap_or(0);
                            ((line_cnt - 1).max(0), line_cnt.max(1), base_file_len as i64)
                        };
                        let base_seq = self
                            .get_binding(session_id, "codex")?
                            .map(|b| b.projected_sequence)
                            .unwrap_or(0);
                        detected = Some(CodexPreserveBase {
                            base_max_ordinal: eff_max_ord,
                            base_next_ordinal: eff_next_ord,
                            base_next_byte_offset: eff_next_byte,
                            base_file_len,
                            rollout_existed,
                            base_canonical_seq: base_seq,
                        });
                    }
                    if let Some(ref b) = detected {
                        if let Ok(enc) = serde_json::to_string(b) {
                            let _ = self.set_coordinator_meta_text(&preserve_key, &enc);
                        }
                    } else {
                        let _ = self.set_coordinator_meta_text(&preserve_key, "none");
                    }
                    detected
                }
            };
            let re: Vec<SessionEvent> = if let Some(ref base) = pb {
                events
                    .into_iter()
                    .filter(|e| e.sequence > base.base_canonical_seq)
                    .collect()
            } else {
                events
            };
            (pb, re, fmsg, cms, None)
        };

        // Stream-friendly prefix sizing (NEVER reads 1.5 GB rollout into RAM!)
        let preserved_prefix_len_opt: Option<u64> = if let Some(ref base) = preserve_base {
            if base.rollout_existed && base.base_file_len > 0 && target_rollout_path.is_file() {
                Some(prefix_effective_len_with_newline(
                    target_rollout_path,
                    base.base_file_len,
                ))
            } else {
                None
            }
        } else {
            None
        };

        let profile = read_codex_runtime_profile(codex_home);
        let ordinal_offset: i64 = if let Some(ref inc) = inc_cursor_opt {
            inc.next_ordinal
        } else {
            preserve_base
                .as_ref()
                .map(|b| b.base_next_ordinal)
                .unwrap_or(0)
        };
        let mut lines: Vec<String> = Vec::new();
        let mut cur_byte_offset: u64 = if let Some(ref inc) = inc_cursor_opt {
            inc.file_len
        } else if let Some(pref_len) = preserved_prefix_len_opt {
            pref_len
        } else if let Some(ref base) = preserve_base {
            base.base_next_byte_offset.max(0) as u64
        } else {
            0
        };
        let mut push_line = |obj: &Value| -> (i64, u64, u64) {
            let ordinal = ordinal_offset + (lines.len() as i64);
            let start_off = cur_byte_offset;
            let mut val = obj.clone();
            if let Some(map) = val.as_object_mut() {
                map.insert("ordinal".into(), json!(ordinal));
            }
            let s = serde_json::to_string(&val).unwrap();
            cur_byte_offset += (s.len() as u64) + 1;
            lines.push(s);
            (ordinal, start_off, cur_byte_offset)
        };

        if preserve_base.is_none() && inc_cursor_opt.is_none() {
            let mut session_meta_payload = serde_json::Map::new();
            if profile.creator_user_id.is_some() || profile.creator_account_id.is_some() {
                session_meta_payload.insert("account_scoped".into(), json!(true));
            }
            if let Some(ref uid) = profile.creator_user_id {
                session_meta_payload.insert("creator_user_id".into(), json!(uid));
            }
            if let Some(ref aid) = profile.creator_account_id {
                session_meta_payload.insert("creator_account_id".into(), json!(aid));
            }
            session_meta_payload.insert("session_id".into(), json!(native_thread_id));
            session_meta_payload.insert("id".into(), json!(native_thread_id));
            session_meta_payload.insert("title".into(), json!(title));
            session_meta_payload.insert("timestamp".into(), json!(now_iso));
            session_meta_payload.insert("cwd".into(), json!(effective_cwd));
            session_meta_payload.insert("runtime_workspace_roots".into(), json!([effective_cwd]));
            session_meta_payload.insert("originator".into(), json!("codex_cli_rs"));
            session_meta_payload.insert("cli_version".into(), json!("0.173.0"));
            let has_history_db = codex_home
                .map(|h| h.join("thread_history_1.sqlite").is_file())
                .unwrap_or(false);
            session_meta_payload.insert("source".into(), json!("cli"));
            session_meta_payload.insert("thread_source".into(), json!("user"));
            if has_history_db {
                session_meta_payload.insert("history_mode".into(), json!("paginated"));
            }
            session_meta_payload.insert("model_provider".into(), json!(profile.model_provider));

            let _ = push_line(&json!({
                "timestamp": now_iso,
                "type": "session_meta",
                "payload": Value::Object(session_meta_payload)
            }));
        }

        // Group chronological canonical events into full-fidelity Codex 0.173+ turns preserving
        // EVERY intermediate step (`reasoning`, `commandExecution`, `mcpToolCall`, commentary &
        // final `agentMessage`) in BOTH rollout `.jsonl` AND `thread_history_1.sqlite` `thread_items`!
        let (_, merged_count) = coalesce_turns_from_events(&render_events);
        let mut results_by_cid: HashMap<String, Vec<&SessionEvent>> = HashMap::new();
        for ev in &render_events {
            if ev.event_type == "message.appended"
                && ev.payload.get("role").and_then(Value::as_str) == Some("tool_result")
            {
                if let Some(cid) = ev.payload.get("call_id").and_then(Value::as_str) {
                    if !cid.is_empty() {
                        results_by_cid.entry(cid.to_string()).or_default().push(ev);
                    }
                }
            }
        }
        let mut consumed_result_seqs: HashSet<u64> = HashSet::new();

        enum CodexStepItem {
            Thinking {
                text: String,
                ts: String,
            },
            Assistant {
                text: String,
                phase: String,
                ts: String,
            },
            Tool {
                call_id: String,
                tool_name: String,
                arguments_json: String,
                output: String,
                command: Option<String>,
                cwd: Option<String>,
                exit_code: Option<i64>,
                is_error: bool,
                ts: String,
            },
        }
        struct CodexRichTurn {
            user_text: String,
            user_ts: String,
            steps: Vec<CodexStepItem>,
        }

        let mut rich_turns: Vec<CodexRichTurn> = Vec::new();
        for ev in &render_events {
            if ev.event_type != "message.appended" {
                continue;
            }
            let role = ev.payload.get("role").and_then(Value::as_str).unwrap_or("");
            match role {
                "user" => {
                    let txt = ev.payload.get("text").and_then(Value::as_str).unwrap_or("");
                    if txt.trim().is_empty() {
                        continue;
                    }
                    if let Some(last) = rich_turns.last_mut() {
                        if last.steps.is_empty() {
                            last.user_text.push_str("\n\n");
                            last.user_text.push_str(txt);
                            continue;
                        }
                    }
                    rich_turns.push(CodexRichTurn {
                        user_text: txt.to_string(),
                        user_ts: ev.recorded_at.clone(),
                        steps: Vec::new(),
                    });
                }
                "thinking" => {
                    let txt = ev.payload.get("text").and_then(Value::as_str).unwrap_or("");
                    if txt.trim().is_empty() {
                        continue;
                    }
                    if rich_turns.is_empty() {
                        rich_turns.push(CodexRichTurn {
                            user_text: String::new(),
                            user_ts: ev.recorded_at.clone(),
                            steps: Vec::new(),
                        });
                    }
                    rich_turns
                        .last_mut()
                        .unwrap()
                        .steps
                        .push(CodexStepItem::Thinking {
                            text: txt.to_string(),
                            ts: ev.recorded_at.clone(),
                        });
                }
                "assistant" => {
                    let txt = ev.payload.get("text").and_then(Value::as_str).unwrap_or("");
                    if txt.trim().is_empty() {
                        continue;
                    }
                    let ph = ev
                        .payload
                        .get("phase")
                        .and_then(Value::as_str)
                        .unwrap_or("final_answer")
                        .to_string();
                    if rich_turns.is_empty() {
                        rich_turns.push(CodexRichTurn {
                            user_text: String::new(),
                            user_ts: ev.recorded_at.clone(),
                            steps: Vec::new(),
                        });
                    }
                    rich_turns
                        .last_mut()
                        .unwrap()
                        .steps
                        .push(CodexStepItem::Assistant {
                            text: txt.to_string(),
                            phase: ph,
                            ts: ev.recorded_at.clone(),
                        });
                }
                "tool_call" => {
                    let cid = ev
                        .payload
                        .get("call_id")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(ToString::to_string)
                        .unwrap_or_else(|| format!("call_nexus_{}", ev.sequence));
                    let name = ev
                        .payload
                        .get("tool_name")
                        .and_then(Value::as_str)
                        .unwrap_or("tool")
                        .to_string();
                    let args = ev
                        .payload
                        .get("arguments_json")
                        .and_then(Value::as_str)
                        .unwrap_or("{}")
                        .to_string();
                    let matched = results_by_cid.get(&cid).and_then(|v| {
                        v.iter()
                            .copied()
                            .find(|r| !consumed_result_seqs.contains(&r.sequence))
                    });
                    let (out_txt, exit_code, is_err, r_cmd, r_cwd, r_ts) =
                        if let Some(res_ev) = matched {
                            consumed_result_seqs.insert(res_ev.sequence);
                            (
                                res_ev
                                    .payload
                                    .get("text")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .to_string(),
                                res_ev.payload.get("exit_code").and_then(Value::as_i64),
                                res_ev
                                    .payload
                                    .get("is_error")
                                    .and_then(Value::as_bool)
                                    .unwrap_or(false),
                                res_ev
                                    .payload
                                    .get("command")
                                    .and_then(Value::as_str)
                                    .map(ToString::to_string),
                                res_ev
                                    .payload
                                    .get("cwd")
                                    .and_then(Value::as_str)
                                    .map(ToString::to_string),
                                res_ev.recorded_at.clone(),
                            )
                        } else {
                            (
                                String::new(),
                                None,
                                false,
                                None,
                                None,
                                ev.recorded_at.clone(),
                            )
                        };
                    let cmd = r_cmd
                        .or_else(|| {
                            ev.payload
                                .get("command")
                                .and_then(Value::as_str)
                                .map(ToString::to_string)
                        })
                        .or_else(|| crate::antigravity_native::extract_command_from_args(&args));
                    let cw = r_cwd.or_else(|| {
                        ev.payload
                            .get("cwd")
                            .and_then(Value::as_str)
                            .map(ToString::to_string)
                    });
                    if rich_turns.is_empty() {
                        rich_turns.push(CodexRichTurn {
                            user_text: String::new(),
                            user_ts: ev.recorded_at.clone(),
                            steps: Vec::new(),
                        });
                    }
                    rich_turns
                        .last_mut()
                        .unwrap()
                        .steps
                        .push(CodexStepItem::Tool {
                            call_id: cid,
                            tool_name: name,
                            arguments_json: args,
                            output: out_txt,
                            command: cmd,
                            cwd: cw,
                            exit_code,
                            is_error: is_err || exit_code.unwrap_or(0) != 0,
                            ts: r_ts,
                        });
                }
                "tool_result" => {
                    if consumed_result_seqs.contains(&ev.sequence) {
                        continue;
                    }
                    consumed_result_seqs.insert(ev.sequence);
                    let cid = ev
                        .payload
                        .get("call_id")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(ToString::to_string)
                        .unwrap_or_else(|| format!("res_nexus_{}", ev.sequence));
                    let name = ev
                        .payload
                        .get("tool_name")
                        .and_then(Value::as_str)
                        .unwrap_or("tool")
                        .to_string();
                    let out_txt = ev
                        .payload
                        .get("text")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    let exit_code = ev.payload.get("exit_code").and_then(Value::as_i64);
                    let is_err = ev
                        .payload
                        .get("is_error")
                        .and_then(Value::as_bool)
                        .unwrap_or(false)
                        || exit_code.unwrap_or(0) != 0;
                    if rich_turns.is_empty() {
                        rich_turns.push(CodexRichTurn {
                            user_text: String::new(),
                            user_ts: ev.recorded_at.clone(),
                            steps: Vec::new(),
                        });
                    }
                    rich_turns
                        .last_mut()
                        .unwrap()
                        .steps
                        .push(CodexStepItem::Tool {
                            call_id: cid,
                            tool_name: name,
                            arguments_json: "{}".into(),
                            output: out_txt,
                            command: ev
                                .payload
                                .get("command")
                                .and_then(Value::as_str)
                                .map(ToString::to_string),
                            cwd: ev
                                .payload
                                .get("cwd")
                                .and_then(Value::as_str)
                                .map(ToString::to_string),
                            exit_code,
                            is_error: is_err,
                            ts: ev.recorded_at.clone(),
                        });
                }
                _ => {}
            }
        }

        let mut history_turns: Vec<CodexHistoryTurnRecord> = Vec::new();
        let id_ns = if preserve_base.is_some() || inc_cursor_opt.is_some() {
            "codex-cont"
        } else {
            "codex"
        };
        let turn_idx_offset = inc_cursor_opt
            .as_ref()
            .map(|i| i.next_turn_idx)
            .unwrap_or(0);
        for (rel_t_idx, rturn) in rich_turns.iter().enumerate() {
            let t_idx = turn_idx_offset + rel_t_idx;
            let turn_id =
                deterministic_uuid_v4(&format!("{id_ns}-turn:{native_thread_id}:{t_idx}"));
            let user_item_id =
                deterministic_uuid_v4(&format!("{id_ns}-uitem:{native_thread_id}:{t_idx}"));
            let start_ms = rfc3339_to_epoch_ms(&rturn.user_ts).unwrap_or(created_ms);
            let mut end_ms = start_ms;
            let mut end_ts = rturn.user_ts.clone();

            let (start_ord, start_byte, _) = push_line(&json!({
                "timestamp": rturn.user_ts,
                "type": "event_msg",
                "payload": {
                    "type": "task_started",
                    "turn_attribution": {
                        "turn_id": turn_id,
                        "turn_trigger": "user",
                        "parent_turn_id": Value::Null,
                        "initiating_agent_path": Value::Null,
                        "root_turn_id": turn_id
                    },
                    "turn_id": turn_id,
                    "root_turn_id": turn_id,
                    "started_at": start_ms / 1_000,
                    "collaboration_mode_kind": "default"
                }
            }));

            let _ = push_line(&json!({
                "timestamp": rturn.user_ts,
                "type": "turn_context",
                "payload": {
                    "turn_id": turn_id,
                    "root_turn_id": turn_id,
                    "cwd": effective_cwd,
                    "approval_policy": "on-request",
                    "sandbox_policy": {"type": "danger-full-access"},
                    "model": profile.model,
                    "collaboration_mode": {
                        "mode": "default",
                        "settings": {
                            "model": profile.model,
                            "reasoning_effort": "medium",
                            "developer_instructions": Value::Null
                        }
                    }
                }
            }));

            let mut items: Vec<CodexHistoryItemRecord> = Vec::new();
            let mut emitted_first_user_id: Option<String> = None;
            if !rturn.user_text.trim().is_empty() {
                emitted_first_user_id = Some(user_item_id.clone());
                let _ = push_line(&json!({
                    "timestamp": rturn.user_ts,
                    "type": "response_item",
                    "payload": {
                        "type": "message",
                        "role": "user",
                        "content": [{"type": "input_text", "text": rturn.user_text}]
                    }
                }));
                let _ = push_line(&json!({
                    "timestamp": rturn.user_ts,
                    "type": "event_msg",
                    "payload": {
                        "type": "user_message",
                        "message": rturn.user_text,
                        "images": [],
                        "local_images": [],
                        "text_elements": []
                    }
                }));
                let (user_item_ord, _, _) = push_line(&json!({
                    "timestamp": rturn.user_ts,
                    "type": "event_msg",
                    "payload": {
                        "type": "item_completed",
                        "thread_id": native_thread_id,
                        "turn_id": turn_id,
                        "item": {
                            "type": "UserMessage",
                            "id": user_item_id,
                            "content": [{"type": "text", "text": rturn.user_text}]
                        },
                        "started_at_ms": start_ms,
                        "completed_at_ms": start_ms
                    }
                }));
                items.push(CodexHistoryItemRecord {
                    item_id: user_item_id.clone(),
                    rollout_ordinal: user_item_ord,
                    created_at_ms: start_ms,
                    started_at_ms: start_ms,
                    completed_at_ms: start_ms,
                    item_type: "userMessage".into(),
                    item_json: serde_json::to_string(&json!({
                        "type": "userMessage",
                        "id": user_item_id,
                        "clientId": Value::Null,
                        "content": [{
                            "type": "text",
                            "text": rturn.user_text,
                            "text_elements": []
                        }]
                    }))
                    .unwrap(),
                });
            }

            let last_assistant_pos = rturn
                .steps
                .iter()
                .rposition(|s| matches!(s, CodexStepItem::Assistant { .. }));
            let mut final_agent_id: Option<String> = None;
            let mut last_agent_msg: Option<String> = None;

            for (s_idx, step) in rturn.steps.iter().enumerate() {
                match step {
                    CodexStepItem::Thinking { text, ts } => {
                        let sms = rfc3339_to_epoch_ms(ts).unwrap_or(end_ms).max(start_ms);
                        end_ms = end_ms.max(sms);
                        end_ts = ts.clone();
                        let rs_id = format!(
                            "rs_{}",
                            &sha256_hex(
                                format!("{id_ns}-rs:{native_thread_id}:{t_idx}:{s_idx}").as_bytes()
                            )[..24]
                        );
                        let (ord, _, _) = push_line(&json!({
                            "timestamp": ts,
                            "type": "response_item",
                            "payload": {
                                "type": "reasoning",
                                "id": rs_id,
                                "summary": [{"type": "summary_text", "text": text}],
                                "content": [{"type": "reasoning_text", "text": text}]
                            }
                        }));
                        items.push(CodexHistoryItemRecord {
                            item_id: rs_id.clone(),
                            rollout_ordinal: ord,
                            created_at_ms: sms,
                            started_at_ms: sms,
                            completed_at_ms: sms,
                            item_type: "reasoning".into(),
                            item_json: serde_json::to_string(&json!({
                                "type": "reasoning",
                                "id": rs_id,
                                "summary": [text],
                                "content": [text]
                            }))
                            .unwrap(),
                        });
                    }
                    CodexStepItem::Tool {
                        call_id,
                        tool_name,
                        arguments_json,
                        output,
                        command,
                        cwd: t_cwd,
                        exit_code,
                        is_error,
                        ts,
                    } => {
                        let sms = rfc3339_to_epoch_ms(ts).unwrap_or(end_ms).max(start_ms);
                        end_ms = end_ms.max(sms);
                        end_ts = ts.clone();
                        let (call_ord, _, _) = push_line(&json!({
                            "timestamp": ts,
                            "type": "response_item",
                            "payload": {
                                "type": "function_call",
                                "name": tool_name,
                                "call_id": call_id,
                                "arguments": arguments_json
                            }
                        }));
                        let _ = push_line(&json!({
                            "timestamp": ts,
                            "type": "response_item",
                            "payload": {
                                "type": "function_call_output",
                                "call_id": call_id,
                                "output": output
                            }
                        }));
                        let item_id = format!(
                            "exec-{}",
                            deterministic_uuid_v4(&format!(
                                "{id_ns}-tool:{native_thread_id}:{t_idx}:{s_idx}:{call_id}"
                            ))
                        );
                        let status_str = if *is_error { "failed" } else { "completed" };
                        let is_shell = crate::antigravity_native::is_shell_tool_name(tool_name)
                            || command.is_some();
                        if is_shell {
                            let cmd_str = command
                                .as_deref()
                                .filter(|s| !s.trim().is_empty())
                                .unwrap_or(tool_name);
                            let eff_tool_cwd = t_cwd
                                .as_deref()
                                .filter(|s| !s.trim().is_empty())
                                .unwrap_or(&effective_cwd);
                            let ec = exit_code.unwrap_or(if *is_error { 1 } else { 0 });
                            items.push(CodexHistoryItemRecord {
                                item_id: item_id.clone(),
                                rollout_ordinal: call_ord,
                                created_at_ms: sms,
                                started_at_ms: sms,
                                completed_at_ms: sms,
                                item_type: "commandExecution".into(),
                                item_json: serde_json::to_string(&json!({
                                    "type": "commandExecution",
                                    "id": item_id,
                                    "pluginId": Value::Null,
                                    "scriptPath": Value::Null,
                                    "command": cmd_str,
                                    "cwd": eff_tool_cwd,
                                    "processId": Value::Null,
                                    "source": "unifiedExecStartup",
                                    "status": status_str,
                                    "commandActions": [],
                                    "aggregatedOutput": output,
                                    "exitCode": ec,
                                    "durationMs": 0
                                }))
                                .unwrap(),
                            });
                        } else {
                            let args_val: Value = serde_json::from_str(arguments_json)
                                .unwrap_or_else(|_| json!({ "raw": arguments_json }));
                            let (server, tool) = if let Some(rest) = tool_name.strip_prefix("mcp_")
                            {
                                rest.split_once('_')
                                    .map(|(s, t)| (s.to_string(), t.to_string()))
                                    .unwrap_or_else(|| ("mcp".into(), rest.into()))
                            } else {
                                ("nexus".into(), tool_name.clone())
                            };
                            let err_val = if *is_error {
                                json!({ "message": output })
                            } else {
                                Value::Null
                            };
                            items.push(CodexHistoryItemRecord {
                                item_id: item_id.clone(),
                                rollout_ordinal: call_ord,
                                created_at_ms: sms,
                                started_at_ms: sms,
                                completed_at_ms: sms,
                                item_type: "mcpToolCall".into(),
                                item_json: serde_json::to_string(&json!({
                                    "type": "mcpToolCall",
                                    "id": item_id,
                                    "server": server,
                                    "tool": tool,
                                    "status": status_str,
                                    "arguments": args_val,
                                    "appContext": Value::Null,
                                    "pluginId": Value::Null,
                                    "readOnlyHint": Value::Null,
                                    "result": {
                                        "content": [{"type": "text", "text": output}]
                                    },
                                    "error": err_val,
                                    "durationMs": 0
                                }))
                                .unwrap(),
                            });
                        }
                    }
                    CodexStepItem::Assistant { text, phase, ts } => {
                        let sms = rfc3339_to_epoch_ms(ts).unwrap_or(end_ms).max(start_ms);
                        end_ms = end_ms.max(sms);
                        end_ts = ts.clone();
                        let eff_phase =
                            if last_assistant_pos == Some(s_idx) && phase != "commentary" {
                                "final_answer"
                            } else {
                                "commentary"
                            };
                        let agent_item_id = format!(
                            "msg_{}",
                            &sha256_hex(
                                format!("{id_ns}-aitem:{native_thread_id}:{t_idx}:{s_idx}")
                                    .as_bytes()
                            )[..24]
                        );
                        let _ = push_line(&json!({
                            "timestamp": ts,
                            "type": "event_msg",
                            "payload": {
                                "type": "agent_message",
                                "message": text,
                                "phase": eff_phase
                            }
                        }));
                        let (agent_item_ord, _, _) = push_line(&json!({
                            "timestamp": ts,
                            "type": "event_msg",
                            "payload": {
                                "type": "item_completed",
                                "thread_id": native_thread_id,
                                "turn_id": turn_id,
                                "item": {
                                    "type": "AgentMessage",
                                    "id": agent_item_id,
                                    "content": [{"type": "Text", "text": text}],
                                    "phase": eff_phase
                                },
                                "started_at_ms": sms,
                                "completed_at_ms": sms
                            }
                        }));
                        let _ = push_line(&json!({
                            "timestamp": ts,
                            "type": "response_item",
                            "payload": {
                                "type": "message",
                                "status": "completed",
                                "id": agent_item_id,
                                "role": "assistant",
                                "content": [{
                                    "type": "output_text",
                                    "text": text,
                                    "annotations": [],
                                    "logprobs": []
                                }],
                                "phase": eff_phase
                            }
                        }));
                        items.push(CodexHistoryItemRecord {
                            item_id: agent_item_id.clone(),
                            rollout_ordinal: agent_item_ord,
                            created_at_ms: sms,
                            started_at_ms: sms,
                            completed_at_ms: sms,
                            item_type: "agentMessage".into(),
                            item_json: serde_json::to_string(&json!({
                                "type": "agentMessage",
                                "id": agent_item_id,
                                "text": text,
                                "phase": eff_phase,
                                "memoryCitation": Value::Null,
                                "delivery": Value::Null
                            }))
                            .unwrap(),
                        });
                        final_agent_id = Some(agent_item_id);
                        last_agent_msg = Some(text.clone());
                    }
                }
            }

            let start_sec = start_ms / 1_000;
            let end_sec = end_ms / 1_000;
            let dur_ms = (end_ms - start_ms).max(0);
            let (end_ord, _, end_byte) = push_line(&json!({
                "timestamp": end_ts,
                "type": "event_msg",
                "payload": {
                    "type": "task_complete",
                    "root_turn_id": turn_id,
                    "turn_id": turn_id,
                    "last_agent_message": last_agent_msg,
                    "started_at": start_sec,
                    "completed_at": end_sec,
                    "duration_ms": dur_ms
                }
            }));

            history_turns.push(CodexHistoryTurnRecord {
                turn_id,
                rollout_ordinal: start_ord,
                rollout_byte_offset: start_byte as i64,
                rollout_end_ordinal: end_ord,
                rollout_end_byte_offset: end_byte as i64,
                started_at: start_sec,
                completed_at: end_sec,
                duration_ms: dur_ms,
                first_user_item_id: emitted_first_user_id,
                final_agent_item_id: final_agent_id,
                items,
            });
        }

        let next_rollout_ordinal = ordinal_offset + (lines.len() as i64);
        let mut delta_bytes = lines.join("\n").into_bytes();
        if !delta_bytes.is_empty() {
            delta_bytes.push(b'\n');
        }
        let (written_len, digest, next_rollout_byte_offset, rollout_exists_now) =
            if let Some(ref inc) = inc_cursor_opt {
                if inc.rollout_exists {
                    if !delta_bytes.is_empty() {
                        let mut f = fs::OpenOptions::new()
                            .append(true)
                            .open(target_rollout_path)?;
                        f.write_all(&delta_bytes)?;
                        f.sync_all()?;
                    }
                    let (d, len) = streaming_file_sha256(target_rollout_path)?;
                    (len as usize, d, len as i64, true)
                } else {
                    let len = delta_bytes.len();
                    let d = sha256_hex(&delta_bytes);
                    (len, d, cur_byte_offset as i64, false)
                }
            } else if let Some(ref base) = preserve_base {
                if preserved_prefix_len_opt.is_some() {
                    // Existing native rollout `.jsonl` on disk: stream-copy `0..base_file_len`
                    // in 64 KiB chunks (ZERO 1.5 GB RAM allocation!) + append continuation lines!
                    self.maybe_record_initial_backup_once(target_rollout_path, now_ms);
                    let (len, d) = atomic_write_prefix_plus_delta(
                        target_rollout_path,
                        base.base_file_len,
                        &delta_bytes,
                    )?;
                    (len as usize, d, len as i64, true)
                } else {
                    // Pre-existing paginated Codex thread whose original `.jsonl` was compressed/removed
                    // (all native turns live in `thread_history_1.sqlite`): DO NOT create a truncated
                    // `.jsonl` file that would mismatch `next_rollout_byte_offset`! Update SQLite only.
                    let len = delta_bytes.len();
                    let d = sha256_hex(&delta_bytes);
                    (len, d, cur_byte_offset as i64, false)
                }
            } else {
                if delta_bytes.is_empty() {
                    delta_bytes.push(b'\n');
                }
                self.maybe_record_initial_backup_once(target_rollout_path, now_ms);
                atomic_write_private(target_rollout_path, &delta_bytes)?;
                let len = delta_bytes.len();
                let d = sha256_hex(&delta_bytes);
                (len, d, len as i64, true)
            };
        let locator = target_rollout_str.clone();

        // Losslessly merge `session_index.jsonl` if `codex_home` is given
        if let Some(chome) = codex_home {
            let idx_path = chome.join("session_index.jsonl");
            let mut existing_lines = Vec::new();
            let mut seen_id = false;
            if idx_path.is_file() {
                if let Ok(raw) = fs::read_to_string(&idx_path) {
                    for ln in raw.lines() {
                        if ln.trim().is_empty() {
                            continue;
                        }
                        if let Ok(v) = serde_json::from_str::<Value>(ln) {
                            if v.get("id").and_then(Value::as_str) == Some(native_thread_id) {
                                seen_id = true;
                            }
                        }
                        existing_lines.push(ln.to_string());
                    }
                }
            }
            if !seen_id {
                existing_lines.push(
                    serde_json::to_string(&json!({
                        "id": native_thread_id,
                        "thread_name": title,
                        "updated_at": now_iso
                    }))
                    .unwrap(),
                );
                let mut idx_bytes = existing_lines.join("\n").into_bytes();
                idx_bytes.push(b'\n');
                atomic_write_private(&idx_path, &idx_bytes)?;
            }

            // Safely sync Codex `state_5.sqlite` `threads` index when already initialized by Codex
            // (never creates a partial state_5.sqlite that would conflict with Codex `_sqlx_migrations`!).
            let state5 = chome.join("state_5.sqlite");
            if state5.is_file() {
                let canon_rollout = fs::canonicalize(target_rollout_path)
                    .unwrap_or_else(|_| target_rollout_path.to_path_buf());
                let sections = self.list_session_sections(session_id).unwrap_or_default();
                let first_sec = sections
                    .first()
                    .map(|(sid, sname)| (sid.as_str(), sname.as_str()));
                upsert_codex_state_5_thread_with_section(
                    &state5,
                    native_thread_id,
                    &canon_rollout,
                    &effective_cwd,
                    &title,
                    &first_user_msg,
                    created_ms,
                    now_ms,
                    preserve_base.is_some(),
                    first_sec,
                )?;
            }

            // Also sync Codex 0.173+ `thread_history_1.sqlite` (`thread_turns`, `thread_items`,
            // `thread_history_projection_state`) so paginated `thread/read(includeTurns=true)`
            // loads instantaneously with all user & agent messages!
            let hist_db = chome.join("thread_history_1.sqlite");
            if hist_db.is_file() {
                let preserve_ord_opt = if let Some(ref inc) = inc_cursor_opt {
                    Some(inc.next_ordinal - 1)
                } else {
                    preserve_base.as_ref().map(|b| b.base_max_ordinal)
                };
                upsert_codex_thread_history(
                    &hist_db,
                    native_thread_id,
                    &history_turns,
                    next_rollout_byte_offset,
                    next_rollout_ordinal,
                    preserve_ord_opt,
                )?;
            }
        }

        let new_inc = CodexIncCursor {
            last_seq: head_seq,
            file_len: next_rollout_byte_offset.max(0) as u64,
            next_ordinal: next_rollout_ordinal,
            next_turn_idx: turn_idx_offset + rich_turns.len(),
            rollout_path: target_rollout_str,
            rollout_exists: rollout_exists_now,
            created_ms,
            first_user_msg,
        };
        if let Ok(enc) = serde_json::to_string(&new_inc) {
            let _ = self.set_coordinator_meta_text(&inc_key, &enc);
        }

        self.record_projection_state(
            session_id,
            "codex",
            native_thread_id,
            &locator,
            written_len as u64,
            head_seq,
            &digest,
            now_ms,
        )?;

        Ok(ProjectionReport {
            session_id: session_id.into(),
            target_harness: "codex".into(),
            native_locator: locator,
            projected_sequence: head_seq,
            written_bytes: written_len,
            content_sha256: digest,
            merged_consecutive_turns: merged_count,
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn record_projection_state(
        &mut self,
        session_id: &str,
        harness_id: &str,
        native_session_id: &str,
        locator: &str,
        written_len: u64,
        head_seq: u64,
        digest: &str,
        now_ms: i64,
    ) -> Result<(), StoreError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT INTO sync_echo_guards(native_locator, content_sha256, projected_sequence, recorded_at_ms, content_byte_len)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(native_locator) DO UPDATE SET
                content_sha256 = excluded.content_sha256,
                projected_sequence = excluded.projected_sequence,
                recorded_at_ms = excluded.recorded_at_ms,
                content_byte_len = excluded.content_byte_len",
            params![locator, digest, head_seq as i64, now_ms, written_len as i64],
        )?;
        tx.execute(
            "INSERT INTO harness_session_bindings(
                session_id, harness_id, native_session_id, native_locator,
                ingest_byte_offset, projected_sequence, sync_mode, updated_at_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'cow_mirror', ?7)
             ON CONFLICT(session_id, harness_id) DO UPDATE SET
                native_session_id = excluded.native_session_id,
                native_locator = excluded.native_locator,
                ingest_byte_offset = excluded.ingest_byte_offset,
                projected_sequence = excluded.projected_sequence,
                updated_at_ms = excluded.updated_at_ms",
            params![
                session_id,
                harness_id,
                native_session_id,
                locator,
                written_len as i64,
                head_seq as i64,
                now_ms
            ],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn session_title(&self, session_id: &str) -> Result<Option<String>, StoreError> {
        let stored: Option<String> = self
            .conn
            .query_row(
                "SELECT title FROM sessions WHERE session_id = ?1",
                [session_id],
                |r| r.get(0),
            )
            .optional()?;
        let needs_fallback = match stored.as_deref().map(str::trim) {
            None | Some("") => true,
            Some(t) => t == session_id || is_valid_uuid(t),
        };
        if !needs_fallback {
            return Ok(stored);
        }
        // Derive a readable single-line title from the first user message when the session
        // has no explicit custom title (O(1) SQL scan avoids full-chain deserialization).
        if let Some(first_user) = self.first_user_message_text(session_id)? {
            let single_line: String = first_user.split_whitespace().collect::<Vec<_>>().join(" ");
            let truncated: String = single_line.chars().take(72).collect();
            if !truncated.is_empty() {
                return Ok(Some(truncated));
            }
        }
        Ok(stored)
    }
}

pub(crate) struct CoalescedTurn {
    pub(crate) role: String,
    pub(crate) text: String,
    pub(crate) timestamp: String,
}

pub(crate) fn coalesce_turns_from_events(events: &[SessionEvent]) -> (Vec<CoalescedTurn>, usize) {
    let mut turns: Vec<CoalescedTurn> = Vec::new();
    let mut merged = 0usize;
    for ev in events {
        if ev.event_type != "message.appended" {
            continue;
        }
        let role = ev.payload.get("role").and_then(Value::as_str).unwrap_or("");
        if role != "user" && role != "assistant" {
            continue;
        }
        let text = ev
            .payload
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if text.is_empty() {
            continue;
        }
        if let Some(last) = turns.last_mut() {
            if last.role == role {
                last.text.push_str("\n\n");
                last.text.push_str(text);
                merged += 1;
                continue;
            }
        }
        turns.push(CoalescedTurn {
            role: role.to_string(),
            text: text.to_string(),
            timestamp: ev.recorded_at.clone(),
        });
    }
    (turns, merged)
}

pub(crate) fn parse_claude_code_lines(
    session_id: &str,
    bytes: &[u8],
    base_offset: usize,
    now_ms: i64,
) -> Result<Vec<EventDraft>, StoreError> {
    parse_claude_code_lines_inner(session_id, bytes, base_offset, now_ms, false)
}

pub(crate) fn parse_claude_code_lines_tolerant(
    session_id: &str,
    bytes: &[u8],
    base_offset: usize,
    now_ms: i64,
) -> Vec<EventDraft> {
    parse_claude_code_lines_inner(session_id, bytes, base_offset, now_ms, true).unwrap_or_default()
}

fn parse_claude_code_lines_inner(
    session_id: &str,
    bytes: &[u8],
    base_offset: usize,
    now_ms: i64,
    skip_malformed: bool,
) -> Result<Vec<EventDraft>, StoreError> {
    let text = String::from_utf8_lossy(bytes);
    let mut drafts = Vec::new();
    let mut cursor = base_offset;
    for raw_line in text.split_inclusive('\n') {
        let line_offset = cursor;
        cursor += raw_line.len();
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let rec: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(e) => {
                if skip_malformed {
                    continue;
                }
                return Err(StoreError::State(format!(
                    "invalid Claude Code JSONL at byte {line_offset}: {e}"
                )));
            }
        };
        let rtype = rec.get("type").and_then(Value::as_str).unwrap_or("");
        if rtype == "custom-title" {
            if let Some(title) = rec.get("customTitle").and_then(Value::as_str) {
                if !title.trim().is_empty() {
                    let mut p = BTreeMap::new();
                    p.insert("title".into(), Value::String(title.trim().to_string()));
                    p.insert("source_harness".into(), Value::String("claude-code".into()));
                    let eid = format!("cc-{session_id}-title-{line_offset}");
                    drafts.push(EventDraft {
                        event_id: eid,
                        session_id: session_id.into(),
                        actor_id: "ingest:claude-code".into(),
                        fencing_token: "1".into(),
                        event_type: "turn.completed".into(),
                        recorded_at: normalize_rfc3339_or_now(
                            rec.get("timestamp").and_then(Value::as_str),
                            now_ms,
                        ),
                        payload: p,
                    });
                }
            }
            continue;
        }
        if !matches!(rtype, "user" | "assistant" | "system") {
            continue;
        }
        let msg = rec.get("message").unwrap_or(&Value::Null);
        let role = msg
            .get("role")
            .and_then(Value::as_str)
            .unwrap_or(rtype)
            .to_string();
        let content = msg.get("content").unwrap_or(&Value::Null);
        let uuid_str = rec
            .get("uuid")
            .and_then(Value::as_str)
            .map(ToString::to_string)
            .unwrap_or_else(|| format!("off-{line_offset}"));
        let ts = normalize_rfc3339_or_now(rec.get("timestamp").and_then(Value::as_str), now_ms);
        let cwd_opt = rec
            .get("cwd")
            .and_then(Value::as_str)
            .map(ToString::to_string);

        // Extract structured `thinking`, `tool_use`, and `tool_result` blocks in authentic
        // chronological order (preserving `[thinking, text]` and `[tool_result, text]` rather than
        // reversing them!) while keeping the canonical `cc-{sid}-{uuid}` event_id for plain text.
        let mut plain_text_parts: Vec<String> = Vec::new();
        let mut pre_text_events: Vec<EventDraft> = Vec::new();
        let mut post_text_events: Vec<EventDraft> = Vec::new();
        let mut saw_plain_text = false;
        if let Value::Array(blocks) = content {
            for (b_idx, block) in blocks.iter().enumerate() {
                let Some(bmap) = block.as_object() else {
                    let t = extract_content_text(block);
                    if !t.trim().is_empty() {
                        saw_plain_text = true;
                        plain_text_parts.push(t);
                    }
                    continue;
                };
                match bmap.get("type").and_then(Value::as_str).unwrap_or("") {
                    "thinking" => {
                        if let Some(th) = bmap
                            .get("thinking")
                            .or_else(|| bmap.get("text"))
                            .and_then(Value::as_str)
                        {
                            let cleaned = th.trim();
                            if !cleaned.is_empty() {
                                let mut tp = BTreeMap::new();
                                tp.insert("role".into(), Value::String("thinking".into()));
                                tp.insert("text".into(), Value::String(cleaned.to_string()));
                                tp.insert(
                                    "source_harness".into(),
                                    Value::String("claude-code".into()),
                                );
                                if let Some(ref c) = cwd_opt {
                                    tp.insert("cwd".into(), Value::String(c.clone()));
                                }
                                let draft = EventDraft {
                                    event_id: format!("cc-{session_id}-{uuid_str}-th-{b_idx}"),
                                    session_id: session_id.into(),
                                    actor_id: "ingest:claude-code".into(),
                                    fencing_token: "1".into(),
                                    event_type: "message.appended".into(),
                                    recorded_at: ts.clone(),
                                    payload: tp,
                                };
                                if saw_plain_text {
                                    post_text_events.push(draft);
                                } else {
                                    pre_text_events.push(draft);
                                }
                            }
                        }
                    }
                    "tool_use" => {
                        let cid = bmap
                            .get("id")
                            .and_then(Value::as_str)
                            .map(ToString::to_string)
                            .unwrap_or_else(|| format!("cc-tc-{uuid_str}-{b_idx}"));
                        let tname = bmap.get("name").and_then(Value::as_str).unwrap_or("tool");
                        let args_str = bmap
                            .get("input")
                            .map(|v| serde_json::to_string(v).unwrap_or_else(|_| "{}".into()))
                            .unwrap_or_else(|| "{}".into());
                        let mut tp = BTreeMap::new();
                        tp.insert("role".into(), Value::String("tool_call".into()));
                        tp.insert("call_id".into(), Value::String(cid.clone()));
                        tp.insert("tool_name".into(), Value::String(tname.to_string()));
                        tp.insert("arguments_json".into(), Value::String(args_str));
                        tp.insert("text".into(), Value::String(format!("tool:{tname}")));
                        tp.insert("source_harness".into(), Value::String("claude-code".into()));
                        if let Some(ref c) = cwd_opt {
                            tp.insert("cwd".into(), Value::String(c.clone()));
                        }
                        let draft = EventDraft {
                            event_id: format!("cc-{session_id}-{uuid_str}-tu-{b_idx}"),
                            session_id: session_id.into(),
                            actor_id: "ingest:claude-code".into(),
                            fencing_token: "1".into(),
                            event_type: "message.appended".into(),
                            recorded_at: ts.clone(),
                            payload: tp,
                        };
                        if saw_plain_text {
                            post_text_events.push(draft);
                        } else {
                            pre_text_events.push(draft);
                        }
                    }
                    "tool_result" => {
                        let cid = bmap
                            .get("tool_use_id")
                            .or_else(|| bmap.get("id"))
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        let out_txt =
                            extract_content_text(bmap.get("content").unwrap_or(&Value::Null));
                        let mut tp = BTreeMap::new();
                        tp.insert("role".into(), Value::String("tool_result".into()));
                        tp.insert("call_id".into(), Value::String(cid.to_string()));
                        tp.insert("text".into(), Value::String(out_txt));
                        if bmap.get("is_error").and_then(Value::as_bool) == Some(true) {
                            tp.insert("is_error".into(), Value::Bool(true));
                        }
                        tp.insert("source_harness".into(), Value::String("claude-code".into()));
                        if let Some(ref c) = cwd_opt {
                            tp.insert("cwd".into(), Value::String(c.clone()));
                        }
                        let draft = EventDraft {
                            event_id: format!("cc-{session_id}-{uuid_str}-tr-{b_idx}"),
                            session_id: session_id.into(),
                            actor_id: "ingest:claude-code".into(),
                            fencing_token: "1".into(),
                            event_type: "message.appended".into(),
                            recorded_at: ts.clone(),
                            payload: tp,
                        };
                        if saw_plain_text {
                            post_text_events.push(draft);
                        } else {
                            pre_text_events.push(draft);
                        }
                    }
                    _ => {
                        let t = extract_content_text(block);
                        if !t.trim().is_empty() {
                            saw_plain_text = true;
                            plain_text_parts.push(t);
                        }
                    }
                }
            }
        } else {
            let t = extract_content_text(content);
            if !t.trim().is_empty() {
                plain_text_parts.push(t);
            }
        }

        drafts.extend(pre_text_events);
        let raw_extracted = plain_text_parts.join("\n");
        let extracted = if role == "user" {
            strip_t3_tool_wrapper_prefix(&raw_extracted)
        } else {
            raw_extracted
        };
        if !extracted.trim().is_empty() {
            let mut p = BTreeMap::new();
            p.insert("role".into(), Value::String(role));
            p.insert("text".into(), Value::String(extracted));
            p.insert("source_harness".into(), Value::String("claude-code".into()));
            p.insert("source_record_id".into(), Value::String(uuid_str.clone()));
            if let Some(ref c) = cwd_opt {
                p.insert("cwd".into(), Value::String(c.clone()));
            }
            p.insert("raw_jsonl_line".into(), Value::String(trimmed.to_string()));

            drafts.push(EventDraft {
                event_id: format!("cc-{session_id}-{uuid_str}"),
                session_id: session_id.into(),
                actor_id: "ingest:claude-code".into(),
                fencing_token: "1".into(),
                event_type: "message.appended".into(),
                recorded_at: ts,
                payload: p,
            });
        }
        drafts.extend(post_text_events);
    }
    Ok(drafts)
}

fn strip_t3_tool_wrapper_prefix(text: &str) -> String {
    let t = text.trim();
    if let Some(rest) = t.strip_prefix("[T3 Code: this message came through T3 Code's tools") {
        if let Some(close_idx) = rest.find(']') {
            return rest[close_idx + 1..].trim().to_string();
        }
        return String::new();
    }
    text.to_string()
}

fn is_synthetic_codex_user_context(text: &str) -> bool {
    let t = text.trim();
    (t.starts_with("<environment_context>") && t.ends_with("</environment_context>"))
        || (t.starts_with("<permissions instructions>")
            && t.ends_with("</permissions instructions>"))
        || (t.starts_with("<collaboration_mode>") && t.ends_with("</collaboration_mode>"))
        || (t.starts_with("<INSTRUCTIONS>") && t.ends_with("</INSTRUCTIONS>"))
        || t.starts_with("# AGENTS.md instructions")
}

pub(crate) fn parse_codex_lines(
    session_id: &str,
    bytes: &[u8],
    base_offset: usize,
    now_ms: i64,
) -> Result<Vec<EventDraft>, StoreError> {
    parse_codex_lines_inner(session_id, bytes, base_offset, now_ms, false)
}

pub(crate) fn parse_codex_lines_tolerant(
    session_id: &str,
    bytes: &[u8],
    base_offset: usize,
    now_ms: i64,
) -> Vec<EventDraft> {
    parse_codex_lines_inner(session_id, bytes, base_offset, now_ms, true).unwrap_or_default()
}

fn parse_codex_lines_inner(
    session_id: &str,
    bytes: &[u8],
    base_offset: usize,
    now_ms: i64,
    skip_malformed: bool,
) -> Result<Vec<EventDraft>, StoreError> {
    let text = String::from_utf8_lossy(bytes);
    let mut drafts = Vec::new();
    let mut seen_call_ids: HashSet<String> = HashSet::new();
    let mut cursor = base_offset;
    for raw_line in text.split_inclusive('\n') {
        let line_offset = cursor;
        cursor += raw_line.len();
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let rec: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(e) => {
                if skip_malformed {
                    continue;
                }
                return Err(StoreError::State(format!(
                    "invalid Codex JSONL at byte {line_offset}: {e}"
                )));
            }
        };
        let rtype = rec.get("type").and_then(Value::as_str).unwrap_or("");
        let ts = normalize_rfc3339_or_now(rec.get("timestamp").and_then(Value::as_str), now_ms);
        let payload_obj = rec.get("payload").unwrap_or(&Value::Null);

        if rtype == "session_meta" {
            let mut p = BTreeMap::new();
            p.insert("source_harness".into(), Value::String("codex".into()));
            if let Some(cwd) = payload_obj.get("cwd").and_then(Value::as_str) {
                p.insert("cwd".into(), Value::String(cwd.to_string()));
            }
            if let Some(title) = payload_obj.get("title").and_then(Value::as_str) {
                p.insert("title".into(), Value::String(title.to_string()));
            }
            p.insert("raw_jsonl_line".into(), Value::String(trimmed.to_string()));
            drafts.push(EventDraft {
                event_id: format!("cdx-{session_id}-meta-{line_offset}"),
                session_id: session_id.into(),
                actor_id: "ingest:codex".into(),
                fencing_token: "1".into(),
                event_type: "session.created".into(),
                recorded_at: ts,
                payload: p,
            });
            continue;
        }

        if rtype != "response_item" {
            continue;
        }
        let item_type = payload_obj
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("");
        let line_hash = &sha256_hex(trimmed.as_bytes())[..16];

        match item_type {
            "message" => {
                let role = payload_obj
                    .get("role")
                    .and_then(Value::as_str)
                    .unwrap_or("user");
                if role != "user" && role != "assistant" {
                    continue;
                }
                let txt = extract_content_text(payload_obj.get("content").unwrap_or(&Value::Null));
                if txt.trim().is_empty()
                    || (role == "user" && is_synthetic_codex_user_context(&txt))
                {
                    continue;
                }
                let mut p = BTreeMap::new();
                p.insert("role".into(), Value::String(role.to_string()));
                p.insert("text".into(), Value::String(txt));
                if let Some(ph) = payload_obj.get("phase").and_then(Value::as_str) {
                    p.insert("phase".into(), Value::String(ph.to_string()));
                }
                p.insert("source_harness".into(), Value::String("codex".into()));
                p.insert("raw_jsonl_line".into(), Value::String(trimmed.to_string()));
                drafts.push(EventDraft {
                    event_id: format!("cdx-{session_id}-msg-{line_offset}-{line_hash}"),
                    session_id: session_id.into(),
                    actor_id: "ingest:codex".into(),
                    fencing_token: "1".into(),
                    event_type: "message.appended".into(),
                    recorded_at: ts,
                    payload: p,
                });
            }
            "reasoning" => {
                let mut parts: Vec<String> = Vec::new();
                for key in ["summary", "content"] {
                    if let Some(arr) = payload_obj.get(key).and_then(Value::as_array) {
                        for item in arr {
                            let t = match item {
                                Value::String(s) => s.clone(),
                                _ => extract_content_text(item),
                            };
                            if !t.trim().is_empty() && !parts.iter().any(|p| p == t.trim()) {
                                parts.push(t.trim().to_string());
                            }
                        }
                    }
                }
                let joined = parts.join("\n");
                if !joined.trim().is_empty() {
                    let mut p = BTreeMap::new();
                    p.insert("role".into(), Value::String("thinking".into()));
                    p.insert("text".into(), Value::String(joined));
                    p.insert("source_harness".into(), Value::String("codex".into()));
                    drafts.push(EventDraft {
                        event_id: format!("cdx-{session_id}-rs-{line_offset}-{line_hash}"),
                        session_id: session_id.into(),
                        actor_id: "ingest:codex".into(),
                        fencing_token: "1".into(),
                        event_type: "message.appended".into(),
                        recorded_at: ts,
                        payload: p,
                    });
                }
            }
            "function_call" | "custom_tool_call" => {
                let cid = payload_obj
                    .get("call_id")
                    .or_else(|| payload_obj.get("id"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let name = payload_obj
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("tool");
                let args = match payload_obj
                    .get("arguments")
                    .or_else(|| payload_obj.get("input"))
                {
                    Some(Value::String(s)) => {
                        if item_type == "custom_tool_call" && !s.trim_start().starts_with('{') {
                            json!({ "input": s }).to_string()
                        } else {
                            s.clone()
                        }
                    }
                    Some(other) => serde_json::to_string(other).unwrap_or_else(|_| "{}".into()),
                    None => "{}".into(),
                };
                let cmd = crate::antigravity_native::extract_command_from_args(&args);
                if !cid.is_empty() {
                    seen_call_ids.insert(cid.to_string());
                }
                let mut p = BTreeMap::new();
                p.insert("role".into(), Value::String("tool_call".into()));
                p.insert("call_id".into(), Value::String(cid.to_string()));
                p.insert("tool_name".into(), Value::String(name.to_string()));
                p.insert("arguments_json".into(), Value::String(args));
                if let Some(c) = cmd {
                    p.insert("command".into(), Value::String(c));
                }
                p.insert("text".into(), Value::String(format!("tool:{name}")));
                p.insert("source_harness".into(), Value::String("codex".into()));
                drafts.push(EventDraft {
                    event_id: format!("cdx-{session_id}-tc-{line_offset}-{line_hash}"),
                    session_id: session_id.into(),
                    actor_id: "ingest:codex".into(),
                    fencing_token: "1".into(),
                    event_type: "message.appended".into(),
                    recorded_at: ts,
                    payload: p,
                });
            }
            "function_call_output" | "custom_tool_call_output" => {
                let cid = payload_obj
                    .get("call_id")
                    .or_else(|| payload_obj.get("id"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if base_offset == 0 && !cid.is_empty() && seen_call_ids.insert(cid.to_string()) {
                    // Synthesize missing preceding tool_call so canonical preserves 1:1 pairing
                    // even when a Codex rollout begins mid-tool-execution!
                    let mut cp = BTreeMap::new();
                    cp.insert("role".into(), Value::String("tool_call".into()));
                    cp.insert("call_id".into(), Value::String(cid.to_string()));
                    cp.insert("tool_name".into(), Value::String("tool".into()));
                    cp.insert("arguments_json".into(), Value::String("{}".into()));
                    cp.insert("text".into(), Value::String("tool:tool".into()));
                    cp.insert("source_harness".into(), Value::String("codex".into()));
                    drafts.push(EventDraft {
                        event_id: format!("cdx-{session_id}-tc-synth-{line_offset}-{line_hash}"),
                        session_id: session_id.into(),
                        actor_id: "ingest:codex".into(),
                        fencing_token: "1".into(),
                        event_type: "message.appended".into(),
                        recorded_at: ts.clone(),
                        payload: cp,
                    });
                }
                let out_txt = extract_content_text(payload_obj);
                let mut p = BTreeMap::new();
                p.insert("role".into(), Value::String("tool_result".into()));
                p.insert("call_id".into(), Value::String(cid.to_string()));
                p.insert("text".into(), Value::String(out_txt));
                p.insert("source_harness".into(), Value::String("codex".into()));
                drafts.push(EventDraft {
                    event_id: format!("cdx-{session_id}-tr-{line_offset}-{line_hash}"),
                    session_id: session_id.into(),
                    actor_id: "ingest:codex".into(),
                    fencing_token: "1".into(),
                    event_type: "message.appended".into(),
                    recorded_at: ts,
                    payload: p,
                });
            }
            "web_search_call" => {
                let cid = payload_obj
                    .get("id")
                    .or_else(|| payload_obj.get("call_id"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let query = payload_obj
                    .pointer("/action/query")
                    .or_else(|| payload_obj.get("query"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let args = json!({ "query": query }).to_string();
                let mut p = BTreeMap::new();
                p.insert("role".into(), Value::String("tool_call".into()));
                p.insert("call_id".into(), Value::String(cid.to_string()));
                p.insert("tool_name".into(), Value::String("web_search".into()));
                p.insert("arguments_json".into(), Value::String(args));
                p.insert("summary".into(), Value::String(query.to_string()));
                p.insert("text".into(), Value::String("tool:web_search".into()));
                p.insert("source_harness".into(), Value::String("codex".into()));
                drafts.push(EventDraft {
                    event_id: format!("cdx-{session_id}-ws-{line_offset}-{line_hash}"),
                    session_id: session_id.into(),
                    actor_id: "ingest:codex".into(),
                    fencing_token: "1".into(),
                    event_type: "message.appended".into(),
                    recorded_at: ts,
                    payload: p,
                });
            }
            _ => {}
        }
    }
    Ok(drafts)
}

/// Generate a deterministic lifecycle `hooks` JSON configuration block invoking `nms-hook`
/// for Claude Code (`settings.json`), Codex (`hooks.json`), Antigravity (`hooks.json`), or Gemini CLI (`settings.json`).
pub fn build_harness_hooks_config(
    harness_id: &str,
    nexus_hook_bin: &Path,
    socket_path: &Path,
) -> Value {
    let bin = nexus_hook_bin.to_string_lossy();
    let sock = socket_path.to_string_lossy();
    let mk_cmd =
        |ev: &str| format!("'{bin}' --socket '{sock}' --harness '{harness_id}' --event '{ev}'");
    if matches!(harness_id, "gemini-cli" | "gemini") {
        return json!({
            "hooks": {
                "SessionStart": [{"hooks": [{"type": "command", "name": "nms-sync", "command": mk_cmd("SessionStart")}]}],
                "BeforeAgent": [{"hooks": [{"type": "command", "name": "nms-lock-prompt", "command": mk_cmd("BeforeAgent")}]}],
                "BeforeTool": [{"hooks": [{"type": "command", "name": "nms-lock-tool", "command": mk_cmd("BeforeTool")}]}],
                "AfterAgent": [{"hooks": [{"type": "command", "name": "nms-stop", "command": mk_cmd("AfterAgent")}]}]
            }
        });
    }
    json!({
        "hooks": {
            "SessionStart": [{"hooks": [{"type": "command", "command": mk_cmd("SessionStart")}]}],
            "UserPromptSubmit": [{"hooks": [{"type": "command", "command": mk_cmd("UserPromptSubmit")}]}],
            "PreToolUse": [{"hooks": [{"type": "command", "command": mk_cmd("PreToolUse")}]}],
            "Stop": [{"hooks": [{"type": "command", "command": mk_cmd("Stop")}]}]
        }
    })
}

/// Safely upsert a thread entry into an existing Codex `state_5.sqlite` (`threads` table)
/// using a bounded `busy_timeout` WAL transaction — NEVER creates a partial DB without Codex's
/// `_sqlx_migrations`, and fails cleanly with `StoreError::Conflict` if Codex holds a write lock.
#[allow(clippy::too_many_arguments)]
pub fn upsert_codex_state_5_thread(
    state5_path: &Path,
    thread_id: &str,
    rollout_path: &Path,
    cwd: &str,
    title: &str,
    first_user_message: &str,
    created_at_ms: i64,
    updated_at_ms: i64,
) -> Result<bool, StoreError> {
    upsert_codex_state_5_thread_inner(
        state5_path,
        thread_id,
        rollout_path,
        cwd,
        title,
        first_user_message,
        created_at_ms,
        updated_at_ms,
        false,
    )
}

#[allow(clippy::too_many_arguments)]
fn upsert_codex_state_5_thread_inner(
    state5_path: &Path,
    thread_id: &str,
    rollout_path: &Path,
    cwd: &str,
    title: &str,
    first_user_message: &str,
    created_at_ms: i64,
    updated_at_ms: i64,
    preserve_existing: bool,
) -> Result<bool, StoreError> {
    upsert_codex_state_5_thread_with_section(
        state5_path,
        thread_id,
        rollout_path,
        cwd,
        title,
        first_user_message,
        created_at_ms,
        updated_at_ms,
        preserve_existing,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
fn upsert_codex_state_5_thread_with_section(
    state5_path: &Path,
    thread_id: &str,
    rollout_path: &Path,
    cwd: &str,
    title: &str,
    first_user_message: &str,
    created_at_ms: i64,
    updated_at_ms: i64,
    preserve_existing: bool,
    section: Option<(&str, &str)>,
) -> Result<bool, StoreError> {
    if !state5_path.is_file() {
        return Ok(false);
    }
    let mut conn = rusqlite::Connection::open_with_flags(
        state5_path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.busy_timeout(std::time::Duration::from_millis(1_000))?;

    let has_threads: bool = conn
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type='table' AND name='threads'",
            [],
            |_| Ok(true),
        )
        .optional()?
        .unwrap_or(false);
    if !has_threads {
        return Ok(false);
    }

    let cols: HashSet<String> = {
        let mut stmt = conn.prepare("PRAGMA table_info(threads)")?;
        let out: HashSet<String> = stmt
            .query_map([], |r| r.get::<_, String>(1))?
            .filter_map(Result::ok)
            .collect();
        out
    };
    if !cols.contains("id") || !cols.contains("rollout_path") {
        return Ok(false);
    }

    let tx = match conn.transaction_with_behavior(TransactionBehavior::Immediate) {
        Ok(t) => t,
        Err(rusqlite::Error::SqliteFailure(err, _))
            if matches!(
                err.code,
                rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
            ) =>
        {
            return Err(StoreError::Conflict(format!(
                "codex state_5.sqlite busy (active writer holds lock): {}",
                state5_path.display()
            )));
        }
        Err(e) => return Err(StoreError::Sql(e)),
    };

    let created_sec = created_at_ms / 1_000;
    let updated_sec = updated_at_ms / 1_000;
    let rollout_str = rollout_path.to_string_lossy().into_owned();
    let preview: String = first_user_message.chars().take(160).collect();
    let has_user = if first_user_message.trim().is_empty() {
        0i64
    } else {
        1i64
    };
    let sandbox_policy = "{\"type\":\"danger-full-access\"}";
    let profile = read_codex_runtime_profile(state5_path.parent());

    // Match or auto-register dual-layer `projects` + `project_roots` + `project_idempotency_keys`
    // by canonical alias-normalized workspace path (preferring existing ChatGPT.app / idempotency-key
    // registered projects over orphan duplicates, never creating empty-root projects).
    let mut synced_project_meta: Option<(String, String, String, String)> = None;
    let matched_project_id: Option<String> = {
        let has_pr: bool = tx
            .query_row(
                "SELECT 1 FROM sqlite_master WHERE type='table' AND name='project_roots'",
                [],
                |_| Ok(true),
            )
            .optional()?
            .unwrap_or(false);
        let has_proj: bool = tx
            .query_row(
                "SELECT 1 FROM sqlite_master WHERE type='table' AND name='projects'",
                [],
                |_| Ok(true),
            )
            .optional()?
            .unwrap_or(false);
        let has_idemp: bool = tx
            .query_row(
                "SELECT 1 FROM sqlite_master WHERE type='table' AND name='project_idempotency_keys'",
                [],
                |_| Ok(true),
            )
            .optional()?
            .unwrap_or(false);
        if has_pr {
            let canon_target = normalize_workspace_alias_path(cwd);
            let mut idemp_by_proj: HashMap<String, String> = HashMap::new();
            if has_idemp {
                let mut stmt =
                    tx.prepare("SELECT project_id, key FROM project_idempotency_keys")?;
                let rows =
                    stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
                for (pid, key) in rows.flatten() {
                    idemp_by_proj.entry(pid).or_insert(key);
                }
            }
            // P2-3: sort by (!has_idempotency_key, root_position, project_position) so primary roots
            // (`r.position == 0`) always beat secondary roots attached to another project!
            let mut matched_candidates: Vec<(bool, i64, i64, String, String, String)> = Vec::new();
            {
                let sql = if has_proj {
                    "SELECT r.project_id, r.path, COALESCE(p.name, ''), COALESCE(r.position, 0), COALESCE(p.position, 999999)
                     FROM project_roots r
                     LEFT JOIN projects p ON p.id = r.project_id
                     ORDER BY COALESCE(r.position, 0) ASC, COALESCE(p.position, 999999) ASC"
                } else {
                    "SELECT project_id, path, '', COALESCE(position, 0), 0 FROM project_roots ORDER BY position ASC"
                };
                let mut stmt = tx.prepare(sql)?;
                let rows = stmt.query_map([], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, i64>(3)?,
                        r.get::<_, i64>(4)?,
                    ))
                })?;
                for (pid, ppath, pname, rpos, ppos) in rows.flatten() {
                    if ppath.trim().is_empty() {
                        continue;
                    }
                    if ppath == cwd || normalize_workspace_alias_path(&ppath) == canon_target {
                        let has_key = idemp_by_proj.contains_key(&pid);
                        matched_candidates.push((!has_key, rpos, ppos, pid, pname, ppath));
                    }
                }
            }
            matched_candidates
                .sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)).then(a.2.cmp(&b.2)));
            let mut found = if let Some((_, _, _, pid, pname, ppath)) =
                matched_candidates.into_iter().next()
            {
                let legacy_id = idemp_by_proj
                    .get(&pid)
                    .cloned()
                    .unwrap_or_else(|| codex_legacy_project_id(&canon_target));
                if has_idemp && !idemp_by_proj.contains_key(&pid) {
                    tx.execute(
                        "INSERT OR IGNORE INTO project_idempotency_keys(key, project_id, created_at_ms)
                         VALUES (?1, ?2, ?3)",
                        params![&legacy_id, &pid, created_at_ms],
                    )?;
                }
                let eff_name = if pname.trim().is_empty() {
                    Path::new(&canon_target)
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("Workspace")
                        .to_string()
                } else {
                    pname
                };
                synced_project_meta = Some((pid.clone(), legacy_id, eff_name, ppath));
                Some(pid)
            } else {
                None
            };
            if found.is_none()
                && has_proj
                && !canon_target.is_empty()
                && canon_target != "."
                && canon_target != "/"
            {
                let pid =
                    deterministic_uuid_v7(&format!("codex-proj:{canon_target}"), created_at_ms);
                let legacy_id = codex_legacy_project_id(&canon_target);
                let pname = Path::new(&canon_target)
                    .file_name()
                    .and_then(|n| n.to_str())
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or("Workspace")
                    .to_string();
                let next_pos: i64 = tx.query_row(
                    "SELECT COALESCE(MAX(position), -1) + 1 FROM projects",
                    [],
                    |r| r.get(0),
                )?;
                tx.execute(
                    "INSERT OR IGNORE INTO projects(id, name, metadata, position, created_at_ms, updated_at_ms)
                     VALUES (?1, ?2, '{}', ?3, ?4, ?5)",
                    params![&pid, &pname, next_pos, created_at_ms, updated_at_ms],
                )?;
                tx.execute(
                    "INSERT OR IGNORE INTO project_roots(project_id, position, path) VALUES (?1, 0, ?2)",
                    params![&pid, &canon_target],
                )?;
                if has_idemp {
                    tx.execute(
                        "INSERT OR IGNORE INTO project_idempotency_keys(key, project_id, created_at_ms)
                         VALUES (?1, ?2, ?3)",
                        params![&legacy_id, &pid, created_at_ms],
                    )?;
                }
                synced_project_meta = Some((pid.clone(), legacy_id, pname, canon_target));
                found = Some(pid);
            }
            found
        } else {
            None
        }
    };

    // Upsert canonical section group into `thread_sections(id, name)` (real 3-column DDL:
    // id, name, appearance) and propagate SQL errors cleanly (zero silent `let _ =` swallowing).
    let (matched_section_id, computed_section_pos): (Option<String>, Option<i64>) = if let Some((
        sec_id,
        sec_name,
    )) = section
    {
        let has_ts: bool = tx
            .query_row(
                "SELECT 1 FROM sqlite_master WHERE type='table' AND name='thread_sections'",
                [],
                |_| Ok(true),
            )
            .optional()?
            .unwrap_or(false);
        if has_ts
            && !sec_id.trim().is_empty()
            && !sec_name.trim().is_empty()
            && !is_valid_uuid(sec_name.trim())
        {
            // P2-2: reuse existing native `thread_sections.id` by case-insensitive name match
            // so canonical UUIDs never duplicate an existing native section or clobber `hostSectionIds.local`!
            let eff_sec_id: String = tx
                .query_row(
                    "SELECT id FROM thread_sections WHERE lower(name) = lower(?1) LIMIT 1",
                    [sec_name],
                    |r| r.get(0),
                )
                .optional()?
                .unwrap_or_else(|| sec_id.to_string());
            tx.execute(
                "INSERT INTO thread_sections(id, name) VALUES (?1, ?2)
                     ON CONFLICT(id) DO UPDATE SET name = excluded.name",
                params![&eff_sec_id, sec_name],
            )?;
            let next_sec_pos: Option<i64> = if cols.contains("section_position") {
                let cur: i64 = tx
                        .query_row(
                            "SELECT COALESCE(MAX(section_position), 0) FROM threads WHERE thread_section_id = ?1",
                            [&eff_sec_id],
                            |r| r.get(0),
                        )
                        .unwrap_or(0);
                Some(cur.saturating_add(1_000_000))
            } else {
                None
            };
            (Some(eff_sec_id), next_sec_pos)
        } else {
            (None, None)
        }
    } else {
        (None, None)
    };

    // Build dynamic column list so we match Codex 0.154 through Codex 0.173+ schemas cleanly
    let mut insert_cols: Vec<&str> = vec![
        "id",
        "rollout_path",
        "created_at",
        "updated_at",
        "source",
        "model_provider",
        "cwd",
        "title",
        "sandbox_policy",
        "approval_mode",
    ];
    let mut updates: Vec<&str> = if preserve_existing {
        vec![
            "rollout_path = CASE WHEN threads.rollout_path != '' THEN threads.rollout_path ELSE excluded.rollout_path END",
            "updated_at = MAX(threads.updated_at, excluded.updated_at)",
            "cwd = CASE WHEN threads.cwd != '' THEN threads.cwd ELSE excluded.cwd END",
            "title = CASE WHEN threads.title = '' THEN excluded.title ELSE threads.title END",
        ]
    } else {
        vec![
            "rollout_path = excluded.rollout_path",
            "updated_at = MAX(threads.updated_at, excluded.updated_at)",
            "cwd = excluded.cwd",
            "title = CASE WHEN threads.title = '' THEN excluded.title ELSE threads.title END",
        ]
    };
    if cols.contains("has_user_event") {
        insert_cols.push("has_user_event");
        updates.push("has_user_event = MAX(threads.has_user_event, excluded.has_user_event)");
    }
    if cols.contains("cli_version") {
        insert_cols.push("cli_version");
        updates.push("cli_version = excluded.cli_version");
    }
    if cols.contains("first_user_message") {
        insert_cols.push("first_user_message");
        updates.push(
            "first_user_message = CASE WHEN threads.first_user_message = '' THEN excluded.first_user_message ELSE threads.first_user_message END",
        );
    }
    if cols.contains("model") {
        insert_cols.push("model");
        updates.push("model = COALESCE(threads.model, excluded.model)");
    }
    if cols.contains("created_at_ms") {
        insert_cols.push("created_at_ms");
    }
    if cols.contains("updated_at_ms") {
        insert_cols.push("updated_at_ms");
        updates.push(
            "updated_at_ms = MAX(COALESCE(threads.updated_at_ms, 0), excluded.updated_at_ms)",
        );
    }
    if cols.contains("thread_source") {
        insert_cols.push("thread_source");
    }
    if cols.contains("preview") {
        insert_cols.push("preview");
        updates.push(
            "preview = CASE WHEN threads.preview = '' THEN excluded.preview ELSE threads.preview END",
        );
    }
    if cols.contains("recency_at") {
        insert_cols.push("recency_at");
        updates.push("recency_at = MAX(threads.recency_at, excluded.recency_at)");
    }
    if cols.contains("recency_at_ms") {
        insert_cols.push("recency_at_ms");
        updates.push("recency_at_ms = MAX(threads.recency_at_ms, excluded.recency_at_ms)");
    }
    if cols.contains("history_mode") {
        insert_cols.push("history_mode");
        updates.push("history_mode = 'paginated'");
    }
    if cols.contains("name") {
        insert_cols.push("name");
        updates.push("name = COALESCE(threads.name, excluded.name)");
    }
    if cols.contains("project_id") && matched_project_id.is_some() {
        insert_cols.push("project_id");
        updates.push("project_id = COALESCE(threads.project_id, excluded.project_id)");
    }
    if cols.contains("thread_section_id") && matched_section_id.is_some() {
        insert_cols.push("thread_section_id");
        updates.push(
            "thread_section_id = COALESCE(excluded.thread_section_id, threads.thread_section_id)",
        );
        if cols.contains("section_position") && computed_section_pos.is_some() {
            insert_cols.push("section_position");
            updates.push(
                "section_position = CASE WHEN threads.thread_section_id = excluded.thread_section_id THEN COALESCE(threads.section_position, excluded.section_position) ELSE excluded.section_position END",
            );
        }
        if cols.contains("section_entered_at_ms") {
            insert_cols.push("section_entered_at_ms");
            updates.push(
                "section_entered_at_ms = CASE WHEN threads.thread_section_id = excluded.thread_section_id THEN COALESCE(threads.section_entered_at_ms, excluded.section_entered_at_ms) ELSE excluded.section_entered_at_ms END",
            );
        }
    }
    if cols.contains("originator") {
        insert_cols.push("originator");
    }
    if cols.contains("creator_user_id") && profile.creator_user_id.is_some() {
        insert_cols.push("creator_user_id");
        updates
            .push("creator_user_id = COALESCE(threads.creator_user_id, excluded.creator_user_id)");
    }
    if cols.contains("creator_account_id") && profile.creator_account_id.is_some() {
        insert_cols.push("creator_account_id");
        updates.push(
            "creator_account_id = COALESCE(threads.creator_account_id, excluded.creator_account_id)",
        );
    }

    let mut vals: Vec<&dyn rusqlite::ToSql> = Vec::with_capacity(insert_cols.len());
    let mut numbered_placeholders: Vec<String> = Vec::with_capacity(insert_cols.len());
    let cli_ver = "0.173.0";
    let src_cli = "cli";
    let thread_src = "user";
    let hist_mode = "paginated";
    let prov = profile.model_provider.as_str();
    let model_str = profile.model.as_str();
    let approval = "on-request";
    let orig = "codex_cli_rs";

    for col in &insert_cols {
        let val: &dyn rusqlite::ToSql = match *col {
            "id" => &thread_id,
            "rollout_path" => &rollout_str,
            "created_at" => &created_sec,
            "updated_at" => &updated_sec,
            "source" => &src_cli,
            "model_provider" => &prov,
            "cwd" => &cwd,
            "title" => &title,
            "sandbox_policy" => &sandbox_policy,
            "approval_mode" => &approval,
            "has_user_event" => &has_user,
            "cli_version" => &cli_ver,
            "first_user_message" => &first_user_message,
            "model" => &model_str,
            "created_at_ms" => &created_at_ms,
            "updated_at_ms" => &updated_at_ms,
            "thread_source" => &thread_src,
            "preview" => &preview,
            "recency_at" => &updated_sec,
            "recency_at_ms" => &updated_at_ms,
            "history_mode" => &hist_mode,
            "name" => &title,
            "project_id" => &matched_project_id,
            "thread_section_id" => &matched_section_id,
            "section_position" => &computed_section_pos,
            "section_entered_at_ms" => &updated_at_ms,
            "originator" => &orig,
            "creator_user_id" => &profile.creator_user_id,
            "creator_account_id" => &profile.creator_account_id,
            _ => &title,
        };
        vals.push(val);
        numbered_placeholders.push(format!("?{}", vals.len()));
    }
    let final_sql = format!(
        "INSERT INTO threads ({}) VALUES ({}) ON CONFLICT(id) DO UPDATE SET {}",
        insert_cols.join(", "),
        numbered_placeholders.join(", "),
        updates.join(", ")
    );
    tx.execute(&final_sql, rusqlite::params_from_iter(vals))?;
    tx.commit()?;
    let _ = conn.execute_batch("PRAGMA wal_checkpoint(PASSIVE);");

    // Dual-layer alignment: synchronize `.codex-global-state.sqlite` so ChatGPT.app sidebar
    // immediately recognizes newly created projects, thread-project assignments, and custom sections!
    if let Some(codex_home) = state5_path.parent() {
        let proj_arg = synced_project_meta
            .as_ref()
            .map(|(app_id, leg_id, pname, root_p)| {
                (
                    app_id.as_str(),
                    leg_id.as_str(),
                    pname.as_str(),
                    root_p.as_str(),
                    created_at_ms,
                    updated_at_ms,
                )
            });
        let sec_arg = matched_section_id.as_deref().and_then(|sid| {
            section
                .map(|(_, sname)| (sid, sname))
                .filter(|(_, sname)| !sname.trim().is_empty() && !is_valid_uuid(sname.trim()))
        });
        if proj_arg.is_some() || sec_arg.is_some() {
            sync_codex_global_state_project_and_section(codex_home, thread_id, proj_arg, sec_arg)?;
        }
    }
    Ok(true)
}

/// Synchronize ChatGPT.app / Codex `.codex-global-state.sqlite` (`settings(scope, key, value)`)
/// dual-layer project & custom-section registries so projects and sections written to
/// `state_5.sqlite` are 100% visible in the desktop sidebar (preventing `ER-006`/`ER-007`).
pub(crate) fn sync_codex_global_state_project_and_section(
    codex_home: &Path,
    thread_id: &str,
    project: Option<(&str, &str, &str, &str, i64, i64)>,
    section: Option<(&str, &str)>,
) -> Result<bool, StoreError> {
    let gs_path = codex_home.join(".codex-global-state.sqlite");
    if !gs_path.is_file() {
        return Ok(false);
    }
    let mut conn = rusqlite::Connection::open_with_flags(
        &gs_path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.busy_timeout(std::time::Duration::from_millis(1_500))?;

    let has_settings: bool = conn
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type='table' AND name='settings'",
            [],
            |_| Ok(true),
        )
        .optional()?
        .unwrap_or(false);
    if !has_settings {
        return Ok(false);
    }

    let tx = match conn.transaction_with_behavior(TransactionBehavior::Immediate) {
        Ok(t) => t,
        Err(rusqlite::Error::SqliteFailure(err, _))
            if matches!(
                err.code,
                rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
            ) =>
        {
            return Err(StoreError::Conflict(format!(
                "codex .codex-global-state.sqlite busy: {}",
                gs_path.display()
            )));
        }
        Err(e) => return Err(StoreError::Sql(e)),
    };

    let read_json = |tx: &rusqlite::Transaction<'_>, scope: &str, key: &str| -> Option<Value> {
        let raw: Option<String> = tx
            .query_row(
                "SELECT value FROM settings WHERE scope = ?1 AND key = ?2",
                params![scope, key],
                |r| r.get(0),
            )
            .optional()
            .ok()
            .flatten();
        raw.and_then(|s| serde_json::from_str::<Value>(&s).ok())
    };
    let write_json = |tx: &rusqlite::Transaction<'_>,
                      scope: &str,
                      key: &str,
                      val: &Value|
     -> Result<(), StoreError> {
        let enc = serde_json::to_string(val)
            .map_err(|e| StoreError::State(format!("encode global-state {key}: {e}")))?;
        tx.execute(
            "INSERT INTO settings(scope, key, value) VALUES (?1, ?2, ?3)
             ON CONFLICT(scope, key) DO UPDATE SET value = excluded.value",
            params![scope, key, enc],
        )?;
        Ok(())
    };

    let mut changed = false;

    // 1. Dual-layer Project registration (`local-projects`, `app-server-project-id-by-legacy-project-id-by-host`,
    //    `project-order`, `unified-sidebar-project-order-v1`, `thread-project-assignments`)
    if let Some((app_proj_id, default_legacy_id, proj_name, root_path, created_ms, updated_ms)) =
        project
    {
        if !app_proj_id.trim().is_empty() && !root_path.trim().is_empty() {
            let codex_home_canon = canonicalize_workspace_cwd(&codex_home.to_string_lossy());
            let default_host_key = format!("local:{codex_home_canon}");
            let mut host_map = read_json(
                &tx,
                "global",
                "app-server-project-id-by-legacy-project-id-by-host",
            )
            .filter(Value::is_object)
            .unwrap_or_else(|| json!({}));

            let host_key = host_map
                .as_object()
                .and_then(|m| {
                    if m.contains_key(&default_host_key) {
                        Some(default_host_key.clone())
                    } else {
                        m.keys().find(|k| k.starts_with("local:")).cloned()
                    }
                })
                .unwrap_or(default_host_key);

            let mut effective_legacy_id = default_legacy_id.to_string();
            let mut host_map_changed = false;
            if let Some(root_obj) = host_map.as_object_mut() {
                let per_host = root_obj
                    .entry(host_key)
                    .or_insert_with(|| Value::Object(serde_json::Map::new()));
                if let Some(hobj) = per_host.as_object_mut() {
                    if let Some((existing_leg, _)) =
                        hobj.iter().find(|(_, v)| v.as_str() == Some(app_proj_id))
                    {
                        effective_legacy_id = existing_leg.clone();
                    } else if hobj.get(&effective_legacy_id).and_then(Value::as_str)
                        != Some(app_proj_id)
                    {
                        hobj.insert(
                            effective_legacy_id.clone(),
                            Value::String(app_proj_id.to_string()),
                        );
                        host_map_changed = true;
                    }
                }
            }
            if host_map_changed {
                write_json(
                    &tx,
                    "global",
                    "app-server-project-id-by-legacy-project-id-by-host",
                    &host_map,
                )?;
                changed = true;
            }

            // `local-projects`
            let mut local_projs = read_json(&tx, "global", "local-projects")
                .filter(Value::is_object)
                .unwrap_or_else(|| json!({}));
            let mut lp_changed = false;
            if let Some(lp_obj) = local_projs.as_object_mut() {
                let needs_insert = match lp_obj.get(&effective_legacy_id) {
                    None => true,
                    Some(v) => v
                        .get("rootPaths")
                        .and_then(Value::as_array)
                        .map(|a| a.is_empty())
                        .unwrap_or(true),
                };
                if needs_insert {
                    lp_obj.insert(
                        effective_legacy_id.clone(),
                        json!({
                            "id": effective_legacy_id,
                            "name": proj_name,
                            "rootPaths": [root_path],
                            "createdAt": created_ms,
                            "updatedAt": updated_ms
                        }),
                    );
                    lp_changed = true;
                }
            }
            if lp_changed {
                write_json(&tx, "global", "local-projects", &local_projs)?;
                changed = true;
            }

            // `project-order`
            let mut proj_order = read_json(&tx, "global", "project-order")
                .filter(Value::is_array)
                .unwrap_or_else(|| json!([]));
            if let Some(arr) = proj_order.as_array_mut() {
                if !arr.iter().any(|v| v.as_str() == Some(&effective_legacy_id)) {
                    arr.push(Value::String(effective_legacy_id.clone()));
                    write_json(&tx, "global", "project-order", &proj_order)?;
                    changed = true;
                }
            }

            // `unified-sidebar-project-order-v1` across every existing `electron-owner-atoms:*` scope
            let order_scopes: Vec<String> = {
                let mut stmt = tx.prepare(
                    "SELECT scope FROM settings
                     WHERE scope LIKE 'electron-owner-atoms:%'
                       AND key = 'unified-sidebar-project-order-v1'",
                )?;
                let out: Vec<String> = stmt
                    .query_map([], |r| r.get::<_, String>(0))?
                    .filter_map(Result::ok)
                    .collect();
                out
            };
            let sidebar_proj_key = format!("codex:project:{effective_legacy_id}");
            for sc in order_scopes {
                if let Some(mut v) = read_json(&tx, &sc, "unified-sidebar-project-order-v1") {
                    if let Some(arr) = v.as_array_mut() {
                        if !arr.iter().any(|x| x.as_str() == Some(&sidebar_proj_key)) {
                            arr.push(Value::String(sidebar_proj_key.clone()));
                            write_json(&tx, &sc, "unified-sidebar-project-order-v1", &v)?;
                            changed = true;
                        }
                    }
                }
            }

            // `thread-project-assignments` + P2-1 (`projectless-thread-ids` removal & `thread-project-membership-host-ids`)
            if !thread_id.trim().is_empty() {
                let mut tpa = read_json(&tx, "global", "thread-project-assignments")
                    .filter(Value::is_object)
                    .unwrap_or_else(|| json!({}));
                let mut tpa_changed = false;
                if let Some(obj) = tpa.as_object_mut() {
                    let cur = obj
                        .get(thread_id)
                        .and_then(|v| v.get("projectId"))
                        .and_then(Value::as_str);
                    if cur != Some(effective_legacy_id.as_str()) {
                        obj.insert(
                            thread_id.to_string(),
                            json!({
                                "projectKind": "local",
                                "projectId": effective_legacy_id
                            }),
                        );
                        tpa_changed = true;
                    }
                }
                if tpa_changed {
                    write_json(&tx, "global", "thread-project-assignments", &tpa)?;
                    changed = true;
                }

                // Remove `thread_id` from `global::projectless-thread-ids` if present
                if let Some(mut plist) = read_json(&tx, "global", "projectless-thread-ids") {
                    if let Some(arr) = plist.as_array_mut() {
                        let before = arr.len();
                        arr.retain(|v| v.as_str() != Some(thread_id));
                        if arr.len() != before {
                            write_json(&tx, "global", "projectless-thread-ids", &plist)?;
                            changed = true;
                        }
                    }
                }

                // Ensure `global::thread-project-membership-host-ids[thread_id] = "local"`
                let mut tmh = read_json(&tx, "global", "thread-project-membership-host-ids")
                    .filter(Value::is_object)
                    .unwrap_or_else(|| json!({}));
                if let Some(obj) = tmh.as_object_mut() {
                    if obj.get(thread_id).and_then(Value::as_str) != Some("local") {
                        obj.insert(thread_id.to_string(), Value::String("local".into()));
                        write_json(&tx, "global", "thread-project-membership-host-ids", &tmh)?;
                        changed = true;
                    }
                }
            }
        }
    }

    // 2. Dual-layer Custom Sections (`sidebar-custom-sections-v3` in `electron-owner-atoms:*`)
    if let Some((sec_id, sec_name)) = section {
        if !sec_id.trim().is_empty()
            && !sec_name.trim().is_empty()
            && !is_valid_uuid(sec_name.trim())
            && !thread_id.trim().is_empty()
        {
            let item_key = format!("codex:thread:local:{thread_id}");
            let sec_scopes: Vec<String> = {
                let mut stmt = tx.prepare(
                    "SELECT scope FROM settings
                     WHERE scope LIKE 'electron-owner-atoms:%'
                       AND key = 'sidebar-custom-sections-v3'",
                )?;
                let out: Vec<String> = stmt
                    .query_map([], |r| r.get::<_, String>(0))?
                    .filter_map(Result::ok)
                    .collect();
                out
            };
            for sc in sec_scopes {
                let Some(mut root_val) = read_json(&tx, &sc, "sidebar-custom-sections-v3") else {
                    continue;
                };
                let Some(accounts) = root_val.as_object_mut() else {
                    continue;
                };
                let acct_count = accounts.len();
                let any_acct_has_sections = accounts.values().any(|v| {
                    v.get("sections")
                        .and_then(Value::as_array)
                        .map(|a| !a.is_empty())
                        .unwrap_or(false)
                });
                let mut scope_changed = false;
                for (acct_idx, (_acct_id, acct_val)) in accounts.iter_mut().enumerate() {
                    let Some(acct_obj) = acct_val.as_object_mut() else {
                        continue;
                    };
                    let has_existing_sec = acct_obj
                        .get("sections")
                        .and_then(Value::as_array)
                        .map(|arr| {
                            !arr.is_empty()
                                && arr.iter().any(|s| {
                                    s.pointer("/hostSectionIds/local").and_then(Value::as_str)
                                        == Some(sec_id)
                                        || s.get("name")
                                            .and_then(Value::as_str)
                                            .map(|n| n.eq_ignore_ascii_case(sec_name))
                                            .unwrap_or(false)
                                })
                        })
                        .unwrap_or(false);
                    let has_any_sections = acct_obj
                        .get("sections")
                        .and_then(Value::as_array)
                        .map(|a| !a.is_empty())
                        .unwrap_or(false);
                    // P2-3: if another account already owns sections, skip empty accounts; if ALL
                    // accounts are empty, target only the first account instead of skipping all!
                    if acct_count > 1
                        && !has_existing_sec
                        && !has_any_sections
                        && (any_acct_has_sections || acct_idx > 0)
                    {
                        continue;
                    }
                    let sections_arr = acct_obj
                        .entry("sections")
                        .or_insert_with(|| Value::Array(Vec::new()));
                    let Some(sec_vec) = sections_arr.as_array_mut() else {
                        continue;
                    };
                    let mut target_ui_id: Option<String> = None;
                    for s in sec_vec.iter_mut() {
                        let matches_id = s.pointer("/hostSectionIds/local").and_then(Value::as_str)
                            == Some(sec_id);
                        let matches_name = s
                            .get("name")
                            .and_then(Value::as_str)
                            .map(|n| n.eq_ignore_ascii_case(sec_name))
                            .unwrap_or(false);
                        if matches_id || matches_name {
                            if let Some(sobj) = s.as_object_mut() {
                                let ui_id = sobj
                                    .get("id")
                                    .and_then(Value::as_str)
                                    .map(ToString::to_string)
                                    .unwrap_or_else(|| {
                                        deterministic_uuid_v4(&format!("codex-ui-sec:{sec_id}"))
                                    });
                                target_ui_id = Some(ui_id);
                                let hmap =
                                    sobj.entry("hostSectionIds").or_insert_with(|| json!({}));
                                if let Some(hm) = hmap.as_object_mut() {
                                    // Preserve an existing authentic native `hostSectionIds.local` when matched by name!
                                    let existing_local = hm
                                        .get("local")
                                        .and_then(Value::as_str)
                                        .filter(|s| !s.trim().is_empty());
                                    if existing_local.is_none() {
                                        hm.insert(
                                            "local".into(),
                                            Value::String(sec_id.to_string()),
                                        );
                                        scope_changed = true;
                                    }
                                }
                                let ikeys = sobj
                                    .entry("itemKeys")
                                    .or_insert_with(|| Value::Array(Vec::new()));
                                if let Some(ik_arr) = ikeys.as_array_mut() {
                                    if !ik_arr.iter().any(|x| x.as_str() == Some(&item_key)) {
                                        ik_arr.push(Value::String(item_key.clone()));
                                        scope_changed = true;
                                    }
                                }
                            }
                            break;
                        }
                    }
                    if target_ui_id.is_none() {
                        let ui_id = deterministic_uuid_v4(&format!("codex-ui-sec:{sec_id}"));
                        sec_vec.push(json!({
                            "id": ui_id,
                            "name": sec_name,
                            "appearance": Value::Null,
                            "hostSectionIds": { "local": sec_id },
                            "itemKeys": [item_key]
                        }));
                        target_ui_id = Some(ui_id);
                        scope_changed = true;
                    }
                    // P2-2: when moving a thread between sections, remove `item_key` from any OTHER section!
                    if let Some(ref active_ui_id) = target_ui_id {
                        for other_sec in sec_vec.iter_mut() {
                            if other_sec.get("id").and_then(Value::as_str)
                                == Some(active_ui_id.as_str())
                            {
                                continue;
                            }
                            if let Some(arr) =
                                other_sec.get_mut("itemKeys").and_then(Value::as_array_mut)
                            {
                                let before = arr.len();
                                arr.retain(|x| x.as_str() != Some(item_key.as_str()));
                                if arr.len() != before {
                                    scope_changed = true;
                                }
                            }
                        }
                    }
                    // P0-1: Real ChatGPT/Codex `sectionOrder` MUST use `"custom:{ui_id}"` prefix!
                    if let Some(ui_id) = target_ui_id {
                        let order_key = format!("custom:{ui_id}");
                        let order = acct_obj
                            .entry("sectionOrder")
                            .or_insert_with(|| Value::Array(Vec::new()));
                        if let Some(ord_arr) = order.as_array_mut() {
                            let before = ord_arr.len();
                            // Clean up any legacy bare `ui_id` lacking the `"custom:"` prefix
                            ord_arr.retain(|x| x.as_str() != Some(&ui_id));
                            if ord_arr.len() != before {
                                scope_changed = true;
                            }
                            if !ord_arr.iter().any(|x| x.as_str() == Some(&order_key)) {
                                ord_arr.push(Value::String(order_key));
                                scope_changed = true;
                            }
                        }
                    }
                    // P1-3: Keep `threadHostIds[thread_id] = "local"` synchronized for every section thread!
                    let thids = acct_obj.entry("threadHostIds").or_insert_with(|| json!({}));
                    if let Some(th_obj) = thids.as_object_mut() {
                        if th_obj.get(thread_id).and_then(Value::as_str) != Some("local") {
                            th_obj.insert(thread_id.to_string(), Value::String("local".into()));
                            scope_changed = true;
                        }
                    }
                }
                if scope_changed {
                    write_json(&tx, &sc, "sidebar-custom-sections-v3", &root_val)?;
                    changed = true;
                }
            }
        }
    }

    tx.commit()?;
    let _ = conn.execute_batch("PRAGMA wal_checkpoint(PASSIVE);");
    Ok(changed)
}

/// Propagate a canonical section membership into BOTH Codex `state_5.sqlite`
/// (`thread_sections(id, name)` + `threads.(thread_section_id, section_position, section_entered_at_ms)`)
/// AND `.codex-global-state.sqlite` (`sidebar-custom-sections-v3`), with zero silent SQL swallowing.
pub(crate) fn upsert_codex_state_5_section_membership(
    state5_path: &Path,
    codex_home: &Path,
    thread_id: &str,
    sec_id: &str,
    sec_name: &str,
    now_ms: i64,
) -> Result<bool, StoreError> {
    if !state5_path.is_file()
        || sec_id.trim().is_empty()
        || sec_name.trim().is_empty()
        || is_valid_uuid(sec_name.trim())
    {
        return Ok(false);
    }
    let mut conn = rusqlite::Connection::open_with_flags(
        state5_path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.busy_timeout(std::time::Duration::from_millis(800))?;
    let has_sec: bool = conn
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type='table' AND name='thread_sections'",
            [],
            |_| Ok(true),
        )
        .optional()?
        .unwrap_or(false);
    if !has_sec {
        return Ok(false);
    }
    let cols: HashSet<String> = {
        let mut stmt = conn.prepare("PRAGMA table_info(threads)")?;
        let out: HashSet<String> = stmt
            .query_map([], |r| r.get::<_, String>(1))?
            .filter_map(Result::ok)
            .collect();
        out
    };
    if !cols.contains("thread_section_id") {
        return Ok(false);
    }
    let tx = match conn.transaction_with_behavior(TransactionBehavior::Immediate) {
        Ok(t) => t,
        Err(rusqlite::Error::SqliteFailure(err, _))
            if matches!(
                err.code,
                rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
            ) =>
        {
            return Err(StoreError::Conflict(format!(
                "codex state_5.sqlite busy during section sync: {}",
                state5_path.display()
            )));
        }
        Err(e) => return Err(StoreError::Sql(e)),
    };
    // P2-2: reuse existing native `thread_sections.id` by case-insensitive name match
    let eff_sec_id: String = tx
        .query_row(
            "SELECT id FROM thread_sections WHERE lower(name) = lower(?1) LIMIT 1",
            [sec_name],
            |r| r.get(0),
        )
        .optional()?
        .unwrap_or_else(|| sec_id.to_string());
    tx.execute(
        "INSERT INTO thread_sections(id, name) VALUES (?1, ?2)
         ON CONFLICT(id) DO UPDATE SET name = excluded.name",
        params![&eff_sec_id, sec_name],
    )?;
    let thread_exists: bool = tx
        .query_row("SELECT 1 FROM threads WHERE id = ?1", [thread_id], |_| {
            Ok(true)
        })
        .optional()?
        .unwrap_or(false);
    if !thread_exists {
        tx.commit()?;
        return Ok(false);
    }
    let next_pos: i64 = if cols.contains("section_position") {
        tx.query_row(
            "SELECT COALESCE(MAX(section_position), 0) + 1000000 FROM threads WHERE thread_section_id = ?1",
            [&eff_sec_id],
            |r| r.get(0),
        )
        .unwrap_or(1_000_000)
    } else {
        1_000_000
    };
    if cols.contains("section_position") && cols.contains("section_entered_at_ms") {
        tx.execute(
            "UPDATE threads
             SET thread_section_id = ?1,
                 section_position = CASE WHEN thread_section_id = ?1 THEN COALESCE(section_position, ?2) ELSE ?2 END,
                 section_entered_at_ms = CASE WHEN thread_section_id = ?1 THEN COALESCE(section_entered_at_ms, ?3) ELSE ?3 END
             WHERE id = ?4 AND COALESCE(thread_section_id, '') != ?1",
            params![&eff_sec_id, next_pos, now_ms, thread_id],
        )?;
    } else {
        tx.execute(
            "UPDATE threads SET thread_section_id = ?1
             WHERE id = ?2 AND COALESCE(thread_section_id, '') != ?1",
            params![&eff_sec_id, thread_id],
        )?;
    }
    tx.commit()?;
    let _ = conn.execute_batch("PRAGMA wal_checkpoint(PASSIVE);");
    let _ = sync_codex_global_state_project_and_section(
        codex_home,
        thread_id,
        None,
        Some((&eff_sec_id, sec_name)),
    )?;
    Ok(true)
}

/// Single shared Codex legacy project ID generator (`P0-2`) used identically across
/// `state_5.sqlite::project_idempotency_keys.key` and `.codex-global-state.sqlite`
/// (`local-projects`, `app-server-project-id-by-legacy-project-id-by-host`, `project-order`,
/// `unified-sidebar-project-order-v1`, `thread-project-assignments`).
pub fn codex_legacy_project_id(canon_root: &str) -> String {
    format!(
        "local-{}",
        &sha256_hex(format!("codex-local-proj:{canon_root}").as_bytes())[..32]
    )
}

#[derive(Debug, Clone)]
pub(crate) struct CodexHistoryItemRecord {
    pub item_id: String,
    pub rollout_ordinal: i64,
    pub created_at_ms: i64,
    pub started_at_ms: i64,
    pub completed_at_ms: i64,
    pub item_type: String,
    pub item_json: String,
}

#[derive(Debug, Clone)]
pub(crate) struct CodexHistoryTurnRecord {
    pub turn_id: String,
    pub rollout_ordinal: i64,
    pub rollout_byte_offset: i64,
    pub rollout_end_ordinal: i64,
    pub rollout_end_byte_offset: i64,
    pub started_at: i64,
    pub completed_at: i64,
    pub duration_ms: i64,
    pub first_user_item_id: Option<String>,
    pub final_agent_item_id: Option<String>,
    pub items: Vec<CodexHistoryItemRecord>,
}

/// Safely upsert paginated turn/item history into an existing Codex `0.173+`
/// `thread_history_1.sqlite` (`thread_turns`, `thread_items`, `thread_history_projection_state`)
/// inside a bounded `busy_timeout` WAL transaction.
pub(crate) fn upsert_codex_thread_history(
    hist_db_path: &Path,
    thread_id: &str,
    turns: &[CodexHistoryTurnRecord],
    next_rollout_byte_offset: i64,
    next_rollout_ordinal: i64,
    preserve_base_max_ordinal: Option<i64>,
) -> Result<bool, StoreError> {
    if !hist_db_path.is_file() {
        return Ok(false);
    }
    let mut conn = rusqlite::Connection::open_with_flags(
        hist_db_path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.busy_timeout(std::time::Duration::from_millis(1_000))?;

    let has_tables: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name IN ('thread_turns', 'thread_items', 'thread_history_projection_state')",
            [],
            |r| r.get(0),
        )
        .unwrap_or(0);
    if has_tables < 3 {
        return Ok(false);
    }

    let tx = match conn.transaction_with_behavior(TransactionBehavior::Immediate) {
        Ok(t) => t,
        Err(rusqlite::Error::SqliteFailure(err, _))
            if matches!(
                err.code,
                rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
            ) =>
        {
            return Err(StoreError::Conflict(format!(
                "codex thread_history_1.sqlite busy: {}",
                hist_db_path.display()
            )));
        }
        Err(e) => return Err(StoreError::Sql(e)),
    };

    if let Some(base_max_ord) = preserve_base_max_ordinal {
        tx.execute(
            "DELETE FROM thread_items WHERE thread_id = ?1 AND rollout_ordinal > ?2",
            params![thread_id, base_max_ord],
        )?;
        tx.execute(
            "DELETE FROM thread_turns WHERE thread_id = ?1 AND rollout_ordinal > ?2",
            params![thread_id, base_max_ord],
        )?;
    } else {
        tx.execute("DELETE FROM thread_items WHERE thread_id = ?1", [thread_id])?;
        tx.execute("DELETE FROM thread_turns WHERE thread_id = ?1", [thread_id])?;
    }

    for turn in turns {
        tx.execute(
            "INSERT OR REPLACE INTO thread_turns (
                thread_id, turn_id, rollout_ordinal, status, error_json,
                started_at, completed_at, duration_ms,
                first_user_item_id, final_agent_item_id,
                rollout_byte_offset, rollout_end_ordinal, rollout_end_byte_offset, root_turn_id
             ) VALUES (?1, ?2, ?3, 'completed', NULL, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?2)",
            params![
                thread_id,
                turn.turn_id,
                turn.rollout_ordinal,
                turn.started_at,
                turn.completed_at,
                turn.duration_ms,
                turn.first_user_item_id,
                turn.final_agent_item_id,
                turn.rollout_byte_offset,
                turn.rollout_end_ordinal,
                turn.rollout_end_byte_offset
            ],
        )?;
        for item in &turn.items {
            tx.execute(
                "INSERT OR REPLACE INTO thread_items (
                    thread_id, turn_id, item_id, rollout_ordinal, created_at_ms,
                    item_json, item_type, updated_at_ordinal, started_at_ms, completed_at_ms
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?4, ?8, ?9)",
                params![
                    thread_id,
                    turn.turn_id,
                    item.item_id,
                    item.rollout_ordinal,
                    item.created_at_ms,
                    item.item_json,
                    item.item_type,
                    item.started_at_ms,
                    item.completed_at_ms
                ],
            )?;
        }
    }

    tx.execute(
        "INSERT OR REPLACE INTO thread_history_projection_state (
            thread_id, next_rollout_byte_offset, next_rollout_ordinal
         ) VALUES (?1, ?2, ?3)",
        params![thread_id, next_rollout_byte_offset, next_rollout_ordinal],
    )?;

    tx.commit()?;
    let _ = conn.execute_batch("PRAGMA wal_checkpoint(PASSIVE);");
    Ok(true)
}

/// Maximum bytes read into RAM during a single incremental JSONL ingest tick (16 MiB).
/// Prevents GB-scale rollout files from causing OOM or multi-minute main-loop stalls.
pub const MAX_INGEST_DELTA_BYTES: usize = 16 * 1024 * 1024;

/// Bounded, line-boundary-safe delta reader for JSONL transcripts.
/// Returns `(effective_start_offset, complete_newline_terminated_bytes, next_byte_offset)`:
/// - If `offset > file_len`, resets to `0`.
/// - If `0 < offset < file_len` and the preceding byte is NOT `\n` (mid-line cursor corruption),
///   streams forward in 64 KiB chunks to align cleanly onto the next `\n`-bounded line.
/// - Reads at most `max_bytes` into RAM; if a single line exceeds `max_bytes` before EOF, skips
///   past that oversized line cleanly in 64 KiB chunks so the tailer never wedges.
/// - Preserves half-line deferral at EOF when the trailing bytes do not yet end with `\n`.
pub fn read_tail_chunk_from_offset(
    path: &Path,
    offset: u64,
    max_bytes: usize,
) -> Result<(u64, Vec<u8>, u64), std::io::Error> {
    let mut f = File::open(path)?;
    let len = f.metadata()?.len();
    let mut pos = if offset <= len { offset } else { 0 };
    if pos >= len {
        return Ok((pos, Vec::new(), pos));
    }

    // 1. Mid-line cursor self-healing: verify the byte immediately before `pos` is `\n`.
    if pos > 0 {
        f.seek(SeekFrom::Start(pos - 1))?;
        let mut prev = [0u8; 1];
        f.read_exact(&mut prev)?;
        if prev[0] != b'\n' {
            let mut scan_buf = [0u8; 64 * 1024];
            let mut cur = pos;
            let mut aligned = None;
            while cur < len {
                let n = f.read(&mut scan_buf)?;
                if n == 0 {
                    break;
                }
                if let Some(nl_idx) = scan_buf[..n].iter().position(|&b| b == b'\n') {
                    aligned = Some(cur + (nl_idx as u64) + 1);
                    break;
                }
                cur += n as u64;
            }
            match aligned {
                Some(next_line) => pos = next_line,
                None => {
                    // Still writing the same incomplete line at EOF — defer safely.
                    return Ok((pos, Vec::new(), pos));
                }
            }
        }
    }

    if pos >= len {
        return Ok((pos, Vec::new(), pos));
    }

    // 2. Bounded read up to `max_bytes`.
    let cap = ((len - pos) as usize).min(max_bytes.max(4096));
    f.seek(SeekFrom::Start(pos))?;
    let mut buf = vec![0u8; cap];
    let mut filled = 0usize;
    while filled < cap {
        let n = f.read(&mut buf[filled..])?;
        if n == 0 {
            break;
        }
        filled += n;
    }
    buf.truncate(filled);

    if let Some(last_nl) = buf.iter().rposition(|&b| b == b'\n') {
        let complete_len = last_nl + 1;
        buf.truncate(complete_len);
        let next_pos = pos + (complete_len as u64);
        return Ok((pos, buf, next_pos));
    }

    // No `\n` in the read window: either a genuine incomplete trailing line at EOF, OR a single
    // oversized JSONL line (> `max_bytes`) in the middle of the file.
    if pos + (filled as u64) >= len {
        return Ok((pos, Vec::new(), pos));
    }

    // Stream past the single oversized line in 64 KiB chunks until `\n` (bounded O(1) RAM).
    let mut cur = pos + (filled as u64);
    let mut scan_buf = [0u8; 64 * 1024];
    while cur < len {
        let n = f.read(&mut scan_buf)?;
        if n == 0 {
            break;
        }
        if let Some(nl_idx) = scan_buf[..n].iter().position(|&b| b == b'\n') {
            let next_pos = cur + (nl_idx as u64) + 1;
            return Ok((pos, Vec::new(), next_pos));
        }
        cur += n as u64;
    }
    // Single oversized line still lacks `\n` at EOF — defer cleanly.
    Ok((pos, Vec::new(), pos))
}

/// Read only trailing bytes from a file starting at `offset` (bounded to `MAX_INGEST_DELTA_BYTES`).
pub fn read_tail_from_offset(path: &Path, offset: u64) -> Result<Vec<u8>, std::io::Error> {
    let mut f = File::open(path)?;
    let len = f.metadata()?.len();
    let pos = if offset <= len { offset } else { 0 };
    f.seek(SeekFrom::Start(pos))?;
    let to_read = ((len - pos) as usize).min(MAX_INGEST_DELTA_BYTES);
    let mut buf = Vec::with_capacity(to_read);
    f.take(to_read as u64).read_to_end(&mut buf)?;
    Ok(buf)
}

#[cfg(test)]
mod worktree_path_tests {
    use super::*;

    #[test]
    fn strip_windows_verbatim_drive_prefix_preserves_unc_and_unix() {
        assert_eq!(
            strip_windows_verbatim_drive_prefix(r"\\?\C:\Users\runner\MainRepo/.git/worktrees/w1"),
            r"C:\Users\runner\MainRepo/.git/worktrees/w1"
        );
        assert_eq!(
            strip_windows_verbatim_drive_prefix(r"\\?\UNC\server\share\repo"),
            r"\\?\UNC\server\share\repo"
        );
        assert_eq!(
            strip_windows_verbatim_drive_prefix("/Users/dev/MainRepo/.git/worktrees/w1"),
            "/Users/dev/MainRepo/.git/worktrees/w1"
        );
    }
}
