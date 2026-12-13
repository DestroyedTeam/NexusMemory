//! Zero-Bind 8-Client Live Session & Project Mesh Auto-Discovery (`mesh_sync.rs`).
//!
//! Automatically discovers brand-new sessions created in ANY registered Tier-1 client
//! (`claude-code`, `codex`, `antigravity`, `gemini-cli`, `opencode`, `pi`, `workbuddy`, `t3code`),
//! automatically registers canonical `sessions` + `projects` + `section_groups`, binds sibling
//! target paths deterministically, and eagerly projects to all other registered clients —
//! with ZERO manual `nexus bind` calls and ZERO echo loops!

use crate::adapters::{
    canonicalize_workspace_cwd, deterministic_uuid_v4, is_valid_uuid,
    resolve_git_worktree_main_root, sha256_hex, uuid5_namespace_url,
};
use crate::coordinator::ProcessLivenessProbe;
use crate::resources::{sanitize_single_segment, t3_embedded_antigravity_profile_dirs};
use crate::store::{EventStore, StoreError};
use crate::time_util::{epoch_ms_to_rfc3339, now_epoch_ms};
use rusqlite::{params, Connection, OpenFlags, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

/// Strict 5-harness live sync set for Nexus Memory System:
/// Codex (CLI + Desktop App), Claude Code CLI, Claude Desktop (Claude / Claude-3p),
/// Antigravity (App/IDE), and Gemini CLI.
pub const LIVE_FIVE_HARNESSES: &[&str] = &[
    "claude-code",
    "claude-desktop",
    "codex",
    "antigravity",
    "gemini-cli",
];

pub const TIER1_EIGHT_CLIENTS: &[&str] = &[
    "claude-code",
    "codex",
    "antigravity",
    "gemini-cli",
    "opencode",
    "pi",
    "workbuddy",
    "t3code",
];

pub const ALL_TWENTY_TWO_CLIENTS: &[&str] = &[
    "claude-code",
    "codex",
    "antigravity",
    "gemini-cli",
    "opencode",
    "pi",
    "workbuddy",
    "t3code",
    "claude-desktop-3p-chat",
    "claude-desktop-3p-cowork",
    "claude-desktop-3p-code",
    "cursor",
    "windsurf",
    "cline-roo",
    "dsh",
    "goose",
    "continue",
    "zed",
    "aider",
    "kiro",
    "amp",
    "trae",
    "warp-oz",
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionWatchMesh {
    pub mesh_id: String,
    pub home_root: String,
    pub project_root: Option<String>,
    pub project_id: String,
    pub harnesses: Vec<String>,
    pub auto_project_siblings: bool,
    #[serde(default)]
    pub min_mtime_ms: i64,
    pub updated_at_ms: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MeshDiscoveryReport {
    pub meshes_checked: usize,
    pub new_sessions_discovered: usize,
    pub projects_auto_registered: usize,
    pub sibling_projections_created: usize,
}

#[derive(Debug, Clone)]
pub(crate) struct DiscoveredNativeSession {
    harness_id: String,
    native_session_id: String,
    native_locator: PathBuf,
}

pub fn encode_cwd_segment(cwd: &str) -> String {
    let norm = cwd.trim().replace('\\', "/");
    if norm.is_empty() || norm == "." {
        return "default-workspace".into();
    }
    let encoded: String = norm
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();
    if encoded.is_empty() {
        "default-workspace".into()
    } else {
        encoded.chars().take(240).collect()
    }
}

pub fn project_slug_from_cwd(cwd: &str, fallback_project_id: &str) -> String {
    let trimmed_fb = fallback_project_id.trim();
    if !trimmed_fb.is_empty() && !trimmed_fb.eq_ignore_ascii_case("default") {
        let s = sanitize_single_segment(trimmed_fb, "project");
        if !s.is_empty() && !s.eq_ignore_ascii_case("default") {
            return s;
        }
    }
    let base = Path::new(cwd)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("workspace");
    let clean = sanitize_single_segment(base, "workspace")
        .to_ascii_lowercase()
        .replace(' ', "-");
    if clean.is_empty() || clean == "default" {
        "workspace".into()
    } else {
        clean
    }
}

/// Resolve the authentic Gemini CLI project slug for `ws_cwd` under `<gemini_home>/projects.json`:
/// 1. Reuses an existing non-`"default"` mapping in `projects.json` for `ws_cwd` (or its canonical path);
/// 2. Otherwise derives a clean lowercase slug from the workspace directory basename (NEVER `"default"`!),
///    disambiguating with a short 6-hex suffix if another distinct workspace already owns that slug.
pub fn resolve_gemini_project_slug(gemini_home: &Path, ws_cwd: &str) -> String {
    let canon_ws = canonicalize_workspace_cwd(ws_cwd);
    let effective_ws = if canon_ws.is_empty() {
        ws_cwd.to_string()
    } else {
        canon_ws
    };
    let pj_path = gemini_home.join("projects.json");
    let existing_map: std::collections::BTreeMap<String, String> = fs::read_to_string(&pj_path)
        .ok()
        .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
        .and_then(|v| v.get("projects").and_then(|p| p.as_object()).cloned())
        .map(|obj| {
            obj.into_iter()
                .filter_map(|(k, v)| v.as_str().map(|s| (k, s.to_string())))
                .collect()
        })
        .unwrap_or_default();

    for (path_key, slug) in &existing_map {
        if slug.eq_ignore_ascii_case("default") || slug.trim().is_empty() {
            continue;
        }
        if path_key == &effective_ws || canonicalize_workspace_cwd(path_key) == effective_ws {
            return slug.clone();
        }
    }

    let base_name = Path::new(&effective_ws)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("workspace");
    let mut base_slug: String = base_name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    while base_slug.contains("--") {
        base_slug = base_slug.replace("--", "-");
    }
    let base_slug = base_slug.trim_matches('-').to_string();
    let candidate = if base_slug.is_empty() || base_slug == "default" {
        format!("ws-{}", &sha256_hex(effective_ws.as_bytes())[..8])
    } else {
        base_slug
    };

    let taken_by_other = existing_map.iter().any(|(path_key, slug)| {
        slug == &candidate
            && path_key != &effective_ws
            && canonicalize_workspace_cwd(path_key) != effective_ws
    });
    if taken_by_other {
        format!("{candidate}-{}", &sha256_hex(effective_ws.as_bytes())[..6])
    } else {
        candidate
    }
}

/// Derive the canonical native `(target_path, extra_home_opt)` for projecting a session into a
/// sibling Harness under `home_root`.
pub fn derive_sibling_target_paths(
    home_root: &Path,
    target_harness: &str,
    native_session_id: &str,
    cwd: &str,
    project_slug: &str,
) -> Option<(PathBuf, Option<PathBuf>)> {
    let safe_id = sanitize_single_segment(native_session_id, "session");
    let enc_cwd = encode_cwd_segment(cwd);
    let claude_enc_cwd = crate::adapters_tier1::claude_project_directory_name(cwd);
    match target_harness {
        "claude-code" => {
            let projects_dir = home_root.join(".claude").join("projects");
            let file_name = format!("{safe_id}.jsonl");
            if let Some(existing_cc) = find_existing_claude_jsonl(&projects_dir, &file_name) {
                return Some((existing_cc, None));
            }
            Some((projects_dir.join(&claude_enc_cwd).join(&file_name), None))
        }
        "claude-desktop" | "claude-desktop-3p-code" => {
            let projects_dir = home_root.join(".claude").join("projects");
            let file_name = format!("{safe_id}.jsonl");
            if let Some(existing_cc) = find_existing_claude_jsonl(&projects_dir, &file_name) {
                return Some((existing_cc, Some(home_root.to_path_buf())));
            }
            Some((
                projects_dir.join(&claude_enc_cwd).join(&file_name),
                Some(home_root.to_path_buf()),
            ))
        }
        "codex" | "codex-cli" | "codex-app" => {
            let codex_home = home_root.join(".codex");
            let uuid = if is_valid_uuid(native_session_id) {
                native_session_id.to_string()
            } else {
                deterministic_uuid_v4(&format!("codex:{native_session_id}"))
            };
            // Reuse an existing Codex rollout path on disk / in `state_5.sqlite` instead of
            // creating duplicate `rollout-<now>-<uuid>.jsonl` files!
            let state5 = codex_home.join("state_5.sqlite");
            if state5.is_file() {
                if let Ok(ro) = Connection::open_with_flags(
                    &state5,
                    OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
                ) {
                    let _ = ro.busy_timeout(std::time::Duration::from_millis(250));
                    if let Ok(Some(rp)) = ro
                        .query_row(
                            "SELECT rollout_path FROM threads WHERE id = ?1",
                            [&uuid],
                            |r| r.get::<_, String>(0),
                        )
                        .optional()
                    {
                        let p = PathBuf::from(&rp);
                        let p_canon = fs::canonicalize(&p).unwrap_or_else(|_| p.clone());
                        let sessions_dir = codex_home.join("sessions");
                        let canon_sessions = fs::canonicalize(&sessions_dir)
                            .unwrap_or_else(|_| sessions_dir.clone());
                        if rp.ends_with(".jsonl")
                            && (p.starts_with(&sessions_dir)
                                || p.starts_with(&canon_sessions)
                                || p_canon.starts_with(&canon_sessions))
                        {
                            return Some((p, Some(codex_home)));
                        }
                    }
                }
            }
            let suffix = format!("-{uuid}.jsonl");
            let mut existing = Vec::new();
            collect_files_with_ext(&codex_home.join("sessions"), "jsonl", &mut existing);
            if let Some(found_rp) = existing.into_iter().rev().find(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .map(|n| n.ends_with(&suffix))
                    .unwrap_or(false)
            }) {
                return Some((found_rp, Some(codex_home)));
            }
            let iso = epoch_ms_to_rfc3339(now_epoch_ms())
                .unwrap_or_else(|_| "2026-12-01T00:00:00Z".into());
            let (yyyy, mm, dd, hhmmss) = if iso.len() >= 19 {
                (
                    &iso[0..4],
                    &iso[5..7],
                    &iso[8..10],
                    iso[11..19].replace(':', "-"),
                )
            } else {
                ("2026", "12", "01", "00-00-00".into())
            };
            Some((
                codex_home
                    .join("sessions")
                    .join(yyyy)
                    .join(mm)
                    .join(dd)
                    .join(format!("rollout-{yyyy}-{mm}-{dd}T{hhmmss}-{uuid}.jsonl")),
                Some(codex_home),
            ))
        }
        "antigravity" => {
            let ag_uuid = if is_valid_uuid(native_session_id) {
                native_session_id.to_string()
            } else {
                deterministic_uuid_v4(&format!("antigravity:{native_session_id}"))
            };
            Some((
                home_root
                    .join(".gemini")
                    .join("antigravity")
                    .join("brain")
                    .join(&ag_uuid),
                None,
            ))
        }
        "gemini-cli" | "gemini" => {
            let gemini_home = home_root.join(".gemini");
            let resolved_slug =
                if project_slug.trim().is_empty() || project_slug.eq_ignore_ascii_case("default") {
                    resolve_gemini_project_slug(&gemini_home, cwd)
                } else {
                    let from_map = resolve_gemini_project_slug(&gemini_home, cwd);
                    if from_map != "default" && !from_map.is_empty() {
                        from_map
                    } else {
                        project_slug.to_string()
                    }
                };
            let chats_dir = gemini_home.join("tmp").join(resolved_slug).join("chats");
            let short_id = &sha256_hex(safe_id.as_bytes())[..8];
            let existing_chat = fs::read_dir(&chats_dir)
                .ok()
                .into_iter()
                .flatten()
                .flatten()
                .map(|e| e.path())
                .find(|p| {
                    let fname = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
                    fname.starts_with("session-")
                        && (fname.ends_with(&format!("-{short_id}.json"))
                            || fname.ends_with(&format!("-{short_id}.jsonl")))
                });
            let target_file = existing_chat.unwrap_or_else(|| {
                let iso = epoch_ms_to_rfc3339(now_epoch_ms())
                    .unwrap_or_else(|_| "2026-12-01T00:00:00Z".into());
                let stamp = if iso.len() >= 16 {
                    iso[0..16].replace(':', "-")
                } else {
                    "2026-12-01T00-00".into()
                };
                chats_dir.join(format!("session-{stamp}-{short_id}.json"))
            });
            Some((target_file, Some(gemini_home)))
        }
        "opencode" => Some((
            home_root
                .join(".local")
                .join("share")
                .join("opencode")
                .join("storage")
                .join("session")
                .join(project_slug)
                .join(format!("{safe_id}.json")),
            None,
        )),
        "pi" => Some((
            home_root
                .join(".pi")
                .join("agent")
                .join("sessions")
                .join(&enc_cwd)
                .join(format!("{safe_id}.jsonl")),
            None,
        )),
        "workbuddy" => {
            let wb_home = home_root.join(".workbuddy");
            let wb_proj = crate::adapters_tier1::workbuddy_project_directory_name(cwd);
            Some((
                wb_home
                    .join("projects")
                    .join(wb_proj)
                    .join(format!("{safe_id}.jsonl")),
                Some(wb_home),
            ))
        }
        "t3code" | "t3-code" => Some((
            home_root
                .join(".t3")
                .join("userdata")
                .join("statev2.sqlite"),
            None,
        )),
        "claude-desktop-3p-chat" => {
            let local_dir = if safe_id.starts_with("local_") {
                safe_id.clone()
            } else {
                format!("local_{safe_id}")
            };
            Some((
                home_root
                    .join(".claude-desktop")
                    .join("chat-sessions")
                    .join(local_dir),
                None,
            ))
        }
        "claude-desktop-3p-cowork" => {
            let local_dir = if safe_id.starts_with("local_") {
                safe_id.clone()
            } else {
                format!("local_{safe_id}")
            };
            Some((
                home_root
                    .join(".claude-desktop")
                    .join("local-agent-mode-sessions")
                    .join(local_dir),
                None,
            ))
        }
        "cursor" => {
            #[cfg(target_os = "macos")]
            let p = home_root
                .join("Library")
                .join("Application Support")
                .join("Cursor")
                .join("User")
                .join("globalStorage")
                .join("state.vscdb");
            #[cfg(target_os = "linux")]
            let p = home_root
                .join(".config")
                .join("Cursor")
                .join("User")
                .join("globalStorage")
                .join("state.vscdb");
            #[cfg(not(any(target_os = "macos", target_os = "linux")))]
            let p = home_root
                .join(".cursor")
                .join("globalStorage")
                .join("state.vscdb");
            Some((p, None))
        }
        "windsurf" => Some((
            home_root
                .join(".codeium")
                .join("windsurf")
                .join("cascade")
                .join(format!("{safe_id}.json")),
            None,
        )),
        "cline" | "roo" | "cline-roo" => Some((
            home_root
                .join(".cline")
                .join("tasks")
                .join(&safe_id)
                .join("api_conversation_history.json"),
            None,
        )),
        "dsh" => Some((
            home_root
                .join(".dsh")
                .join("sessions")
                .join(format!("{safe_id}.jsonl")),
            None,
        )),
        "goose" => Some((
            home_root
                .join(".local")
                .join("share")
                .join("goose")
                .join("sessions")
                .join(format!("{safe_id}.jsonl")),
            None,
        )),
        "continue" => Some((
            home_root
                .join(".continue")
                .join("sessions")
                .join(format!("{safe_id}.json")),
            None,
        )),
        "zed" => Some((
            home_root
                .join(".config")
                .join("zed")
                .join("threads")
                .join(format!("{safe_id}.json")),
            None,
        )),
        "aider" => Some((
            home_root
                .join(".aider")
                .join("projects")
                .join(&enc_cwd)
                .join(format!("{safe_id}.aider.chat.history.md")),
            None,
        )),
        "kiro" => Some((
            home_root
                .join(".kiro")
                .join("sessions")
                .join("cli")
                .join(format!("{safe_id}.jsonl")),
            None,
        )),
        "amp" => Some((
            home_root
                .join(".local")
                .join("share")
                .join("amp")
                .join("threads")
                .join(format!("T-{safe_id}.json")),
            None,
        )),
        "trae" => Some((
            home_root
                .join(".trae")
                .join("trajectories")
                .join(format!("{safe_id}.json")),
            None,
        )),
        "warp" | "oz" | "warp-oz" => Some((
            home_root
                .join(".warp")
                .join("sessions")
                .join(format!("{safe_id}.json")),
            None,
        )),
        _ => None,
    }
}

/// Infer the sibling `extra_home` (e.g. `.codex`, `.gemini`, `.workbuddy`) from an already-bound
/// `native_locator` so eager sibling projections keep `session_index.jsonl`, `projects.json`, and
/// `workbuddy.db` up to date on every turn!
pub fn infer_extra_home_from_locator(harness_id: &str, locator: &str) -> Option<PathBuf> {
    let raw = locator.split('#').next().unwrap_or(locator);
    let p = Path::new(raw);
    match harness_id {
        "claude-desktop" | "claude-desktop-3p-code" => {
            let mut cur = p.parent();
            while let Some(d) = cur {
                if d.file_name().and_then(|n| n.to_str()) == Some(".claude") {
                    return d.parent().map(Path::to_path_buf);
                }
                cur = d.parent();
            }
            None
        }
        "codex" | "codex-cli" | "codex-app" => {
            let mut cur = p.parent();
            while let Some(d) = cur {
                if d.file_name().and_then(|n| n.to_str()) == Some(".codex") {
                    return Some(d.to_path_buf());
                }
                cur = d.parent();
            }
            None
        }
        "gemini-cli" | "gemini" => {
            let mut cur = p.parent();
            while let Some(d) = cur {
                if d.file_name().and_then(|n| n.to_str()) == Some(".gemini") {
                    return Some(d.to_path_buf());
                }
                cur = d.parent();
            }
            None
        }
        "workbuddy" => {
            let mut cur = p.parent();
            while let Some(d) = cur {
                if d.file_name().and_then(|n| n.to_str()) == Some(".workbuddy") {
                    return Some(d.to_path_buf());
                }
                cur = d.parent();
            }
            None
        }
        _ => None,
    }
}

fn find_existing_claude_jsonl(projects_dir: &Path, file_name: &str) -> Option<PathBuf> {
    let rd = fs::read_dir(projects_dir).ok()?;
    let mut dirs: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
    dirs.sort();
    for dir in dirs {
        if !dir.is_dir() {
            continue;
        }
        let cand = dir.join(file_name);
        if cand.is_file() && fs::metadata(&cand).map(|m| m.len()).unwrap_or(0) > 0 {
            return Some(cand);
        }
    }
    None
}

fn collect_files_with_ext(root: &Path, ext: &str, out: &mut Vec<PathBuf>) {
    if !root.is_dir() {
        return;
    }
    let mut stack = vec![root.to_path_buf()];
    while let Some(cur) = stack.pop() {
        let Ok(rd) = fs::read_dir(&cur) else { continue };
        for ent in rd.flatten() {
            let p = ent.path();
            let Ok(meta) = fs::symlink_metadata(&p) else {
                continue;
            };
            if meta.file_type().is_symlink() {
                continue;
            }
            if meta.is_dir() {
                stack.push(p);
            } else if meta.is_file() {
                let fname = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
                if fname.starts_with('.') {
                    continue;
                }
                if p.extension().and_then(|e| e.to_str()) == Some(ext) {
                    out.push(p);
                }
            }
        }
    }
    out.sort();
}

fn is_ephemeral_scratch_path(path_str: &str) -> bool {
    path_str.contains("/.t3/scratch/")
        || path_str.contains("\\.t3\\scratch\\")
        || path_str.contains("--t3-scratch-")
        || path_str.contains("/subagents/")
        || path_str.contains("\\subagents\\")
        || path_str.contains("pytest-of-")
}

fn is_ephemeral_workspace_for_home(path_str: &str, home_root: &Path) -> bool {
    if is_ephemeral_scratch_path(path_str) {
        return true;
    }
    let home_s = home_root.to_string_lossy();
    let home_is_temp = home_s.starts_with("/tmp")
        || home_s.starts_with("/private/tmp")
        || home_s.starts_with("/var/folders")
        || home_s.starts_with("/private/var/folders")
        || home_s.contains("AppData\\Local\\Temp");
    if home_is_temp {
        return false;
    }
    let norm = path_str
        .trim()
        .trim_start_matches("file://")
        .trim_end_matches('/');
    norm == "/tmp"
        || norm.starts_with("/tmp/")
        || norm == "/private/tmp"
        || norm.starts_with("/private/tmp/")
        || norm.starts_with("/var/folders/")
        || norm.starts_with("/private/var/folders/")
}

fn claude_jsonl_is_sidechain(path: &Path, home_root: &Path) -> bool {
    let Ok(f) = fs::File::open(path) else {
        return false;
    };
    use std::io::{BufRead, BufReader};
    let reader = BufReader::new(f);
    for line in reader.lines().take(8).flatten() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(trimmed) {
            if v.get("isSidechain").and_then(|b| b.as_bool()) == Some(true) {
                return true;
            }
            if let Some(cwd) = v.get("cwd").and_then(|s| s.as_str()) {
                if is_ephemeral_workspace_for_home(cwd, home_root) {
                    return true;
                }
            }
            let t = v.get("type").and_then(|s| s.as_str()).unwrap_or("");
            if t == "user" || t == "assistant" {
                return false;
            }
        }
    }
    false
}

/// Inspect the first 3 lines of a Codex `rollout-*.jsonl` file in a single open:
/// returns `(is_subagent_or_scratch, authoritative_session_meta_id)`.
/// Reading `session_meta.payload.session_id` (or `id`) prevents segmented rollout files like
/// `rollout-...-<thread_id>_<segment_id>.jsonl` from splitting into ghost duplicate sessions!
fn inspect_codex_rollout_meta(path: &Path, home_root: &Path) -> (bool, Option<String>) {
    let Ok(f) = fs::File::open(path) else {
        return (false, None);
    };
    use std::io::{BufRead, BufReader};
    let reader = BufReader::new(f);
    for line in reader.lines().take(3).flatten() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(trimmed) {
            if v.get("type").and_then(|s| s.as_str()) == Some("session_meta") {
                if let Some(p) = v.get("payload") {
                    if p.get("agent_role")
                        .and_then(|s| s.as_str())
                        .map(|s| !s.trim().is_empty())
                        .unwrap_or(false)
                    {
                        return (true, None);
                    }
                    if p.get("cwd")
                        .and_then(|s| s.as_str())
                        .map(|c| is_ephemeral_workspace_for_home(c, home_root))
                        .unwrap_or(false)
                    {
                        return (true, None);
                    }
                    let meta_sid = p
                        .get("session_id")
                        .or_else(|| p.get("id"))
                        .and_then(|s| s.as_str())
                        .map(str::trim)
                        .filter(|s| !s.is_empty() && !s.starts_with("mesh-"))
                        .map(ToString::to_string);
                    return (false, meta_sid);
                }
                return (false, None);
            }
        }
    }
    (false, None)
}

pub(crate) fn discover_harness_sessions(
    home_root: &Path,
    harness: &str,
) -> Vec<DiscoveredNativeSession> {
    let mut found = Vec::new();
    match harness {
        "claude-code" => {
            let mut files = Vec::new();
            collect_files_with_ext(
                &home_root.join(".claude").join("projects"),
                "jsonl",
                &mut files,
            );
            for f in files {
                let f_str = f.to_string_lossy();
                if is_ephemeral_scratch_path(&f_str) {
                    continue;
                }
                if let Some(stem) = f.file_stem().and_then(|s| s.to_str()) {
                    if stem.is_empty() || stem.starts_with("mesh-") {
                        continue;
                    }
                    if fs::metadata(&f).map(|m| m.len()).unwrap_or(0) == 0 {
                        continue;
                    }
                    if claude_jsonl_is_sidechain(&f, home_root) {
                        continue;
                    }
                    found.push(DiscoveredNativeSession {
                        harness_id: "claude-code".into(),
                        native_session_id: stem.to_string(),
                        native_locator: f,
                    });
                }
            }
        }
        "claude-desktop" | "claude-desktop-3p-code" => {
            let dirs = crate::adapters_tier1::discover_claude_desktop_code_session_dirs_from_root(
                home_root,
            );
            let mut seen_cli_ids = std::collections::HashSet::new();
            for user_dir in dirs {
                let Ok(rd) = fs::read_dir(&user_dir) else {
                    continue;
                };
                let mut entries: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
                entries.sort();
                for p in entries {
                    let fname = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
                    if !fname.starts_with("local_") || !fname.ends_with(".json") {
                        continue;
                    }
                    let Ok(raw) = fs::read_to_string(&p) else {
                        continue;
                    };
                    let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw) else {
                        continue;
                    };
                    if val.get("isArchived").and_then(|b| b.as_bool()) == Some(true) {
                        continue;
                    }
                    let Some(cli_sid) = val
                        .get("cliSessionId")
                        .and_then(|s| s.as_str())
                        .filter(|s| !s.trim().is_empty() && !s.starts_with("mesh-"))
                    else {
                        continue;
                    };
                    let cwd = val
                        .get("cwd")
                        .or_else(|| val.get("originCwd"))
                        .and_then(|s| s.as_str())
                        .unwrap_or("");
                    if is_ephemeral_workspace_for_home(cwd, home_root) {
                        continue;
                    }
                    if !seen_cli_ids.insert(cli_sid.to_string()) {
                        continue;
                    }
                    let enc = crate::adapters_tier1::claude_project_directory_name(cwd);
                    let cc_jsonl = home_root
                        .join(".claude")
                        .join("projects")
                        .join(&enc)
                        .join(format!("{cli_sid}.jsonl"));
                    if cc_jsonl.is_file()
                        && fs::metadata(&cc_jsonl).map(|m| m.len()).unwrap_or(0) > 0
                    {
                        found.push(DiscoveredNativeSession {
                            harness_id: harness.into(),
                            native_session_id: cli_sid.to_string(),
                            native_locator: p,
                        });
                    }
                }
            }
        }
        "codex" | "codex-cli" | "codex-app" => {
            let mut files = Vec::new();
            collect_files_with_ext(
                &home_root.join(".codex").join("sessions"),
                "jsonl",
                &mut files,
            );
            let mut codex_best_by_id: std::collections::BTreeMap<String, (u128, u64, PathBuf)> =
                std::collections::BTreeMap::new();
            for f in files {
                if let Some(stem) = f.file_stem().and_then(|s| s.to_str()) {
                    if stem.contains("mesh-") {
                        continue;
                    }
                    let Ok(meta) = fs::metadata(&f) else {
                        continue;
                    };
                    let f_len = meta.len();
                    if f_len == 0 {
                        continue;
                    }
                    let (is_skip, meta_sid) = inspect_codex_rollout_meta(&f, home_root);
                    if is_skip {
                        continue;
                    }
                    let nid = if let Some(msid) = meta_sid {
                        msid
                    } else if stem.len() >= 73
                        && stem.as_bytes()[stem.len() - 37] == b'_'
                        && is_valid_uuid(&stem[stem.len() - 73..stem.len() - 37])
                        && is_valid_uuid(&stem[stem.len() - 36..])
                    {
                        // Segmented rollout filename `<thread_id>_<segment_id>.jsonl` -> keep `<thread_id>`!
                        stem[stem.len() - 73..stem.len() - 37].to_string()
                    } else if stem.len() >= 36 && is_valid_uuid(&stem[stem.len() - 36..]) {
                        stem[stem.len() - 36..].to_string()
                    } else {
                        stem.strip_prefix("rollout-").unwrap_or(stem).to_string()
                    };
                    if nid.starts_with("mesh-") {
                        continue;
                    }
                    let mtime_ns = meta
                        .modified()
                        .ok()
                        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                        .map(|d| d.as_nanos())
                        .unwrap_or(0);
                    let replace = match codex_best_by_id.get(&nid) {
                        None => true,
                        Some((prev_m, prev_len, _)) => {
                            mtime_ns > *prev_m || (mtime_ns == *prev_m && f_len > *prev_len)
                        }
                    };
                    if replace {
                        codex_best_by_id.insert(nid, (mtime_ns, f_len, f));
                    }
                }
            }
            for (nid, (_, _, f)) in codex_best_by_id {
                found.push(DiscoveredNativeSession {
                    harness_id: "codex".into(),
                    native_session_id: nid,
                    native_locator: f,
                });
            }
        }
        "antigravity" => {
            let ag_root = home_root.join(".gemini").join("antigravity");
            let summaries_db = ag_root.join("conversation_summaries.db");
            let convs_dir = ag_root.join("conversations");
            let brain_dir = ag_root.join("brain");
            let mut seen = std::collections::HashSet::new();

            if summaries_db.is_file() {
                if let Ok(ro) = Connection::open_with_flags(
                    &summaries_db,
                    OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
                ) {
                    let _ = ro.busy_timeout(std::time::Duration::from_millis(500));
                    let sql = "SELECT conversation_id, COALESCE(workspace_uris, '')
                               FROM conversation_summaries
                               WHERE COALESCE(parent_conversation_id, '') = ''
                                 AND conversation_id NOT LIKE 'mesh-%'
                                 AND COALESCE(killed, 0) = 0
                               ORDER BY last_modified_time DESC";
                    if let Ok(mut stmt) = ro.prepare(sql) {
                        if let Ok(rows) = stmt
                            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
                        {
                            for (cid, ws_uris) in rows.flatten() {
                                if cid.trim().is_empty()
                                    || is_ephemeral_workspace_for_home(
                                        ws_uris.trim_matches(|c| c == '[' || c == ']' || c == '"'),
                                        home_root,
                                    )
                                {
                                    continue;
                                }
                                let conv_db = convs_dir.join(format!("{cid}.db"));
                                if conv_db.is_file() {
                                    seen.insert(cid.clone());
                                    found.push(DiscoveredNativeSession {
                                        harness_id: "antigravity".into(),
                                        native_session_id: cid,
                                        native_locator: conv_db,
                                    });
                                } else {
                                    let bdir = brain_dir.join(&cid);
                                    let transcript = bdir
                                        .join(".system_generated")
                                        .join("logs")
                                        .join("transcript.jsonl");
                                    if transcript.is_file()
                                        && fs::metadata(&transcript).map(|m| m.len()).unwrap_or(0)
                                            > 0
                                    {
                                        seen.insert(cid.clone());
                                        found.push(DiscoveredNativeSession {
                                            harness_id: "antigravity".into(),
                                            native_session_id: cid,
                                            native_locator: bdir,
                                        });
                                    }
                                }
                            }
                        }
                    }
                }
            }

            if !summaries_db.is_file() && brain_dir.is_dir() {
                if let Ok(rd) = fs::read_dir(&brain_dir) {
                    let mut kids: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
                    kids.sort();
                    for dir in kids {
                        if !dir.is_dir() {
                            continue;
                        }
                        let Some(name) = dir.file_name().and_then(|n| n.to_str()) else {
                            continue;
                        };
                        if name.starts_with("mesh-") || !seen.insert(name.to_string()) {
                            continue;
                        }
                        let transcript = dir
                            .join(".system_generated")
                            .join("logs")
                            .join("transcript.jsonl");
                        if transcript.is_file()
                            && fs::metadata(&transcript).map(|m| m.len()).unwrap_or(0) > 0
                        {
                            found.push(DiscoveredNativeSession {
                                harness_id: "antigravity".into(),
                                native_session_id: name.to_string(),
                                native_locator: dir,
                            });
                        }
                    }
                }
            }

            // Also discover active T3 Code embedded Antigravity ACP sessions as a STRICT
            // READ-ONLY ingest source (`harness_id = "antigravity-acp"`): Nexus Memory reads
            // their `conversations/<uuid>.db` WAL concurrently with `SQLITE_OPEN_READ_ONLY`
            // and projects ONE-WAY to the 5 standalone harnesses without EVER writing into
            // `~/.t3/userdata/`!
            for prof in t3_embedded_antigravity_profile_dirs(home_root) {
                let acp_root = prof.join("antigravity-acp");
                let acp_summaries = acp_root.join("conversation_summaries.db");
                let acp_convs = acp_root.join("conversations");
                if !acp_summaries.is_file() || !acp_convs.is_dir() {
                    continue;
                }
                if let Ok(ro) = Connection::open_with_flags(
                    &acp_summaries,
                    OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
                ) {
                    let _ = ro.busy_timeout(std::time::Duration::from_millis(500));
                    let sql = "SELECT conversation_id, COALESCE(workspace_uris, '')
                               FROM conversation_summaries
                               WHERE COALESCE(parent_conversation_id, '') = ''
                                 AND conversation_id NOT LIKE 'mesh-%'
                                 AND COALESCE(killed, 0) = 0
                               ORDER BY last_modified_time DESC";
                    if let Ok(mut stmt) = ro.prepare(sql) {
                        if let Ok(rows) = stmt
                            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
                        {
                            for (cid, ws_uris) in rows.flatten() {
                                if cid.trim().is_empty()
                                    || is_ephemeral_workspace_for_home(
                                        ws_uris.trim_matches(|c| c == '[' || c == ']' || c == '"'),
                                        home_root,
                                    )
                                {
                                    continue;
                                }
                                let conv_db = acp_convs.join(format!("{cid}.db"));
                                if conv_db.is_file() {
                                    found.push(DiscoveredNativeSession {
                                        harness_id: "antigravity-acp".into(),
                                        native_session_id: cid,
                                        native_locator: conv_db,
                                    });
                                }
                            }
                        }
                    }
                }
            }
        }
        "gemini-cli" | "gemini" => {
            let mut files = Vec::new();
            collect_files_with_ext(&home_root.join(".gemini").join("tmp"), "json", &mut files);
            collect_files_with_ext(&home_root.join(".gemini").join("tmp"), "jsonl", &mut files);
            for f in files {
                let in_chats = f
                    .parent()
                    .and_then(|p| p.file_name())
                    .and_then(|n| n.to_str())
                    == Some("chats");
                if !in_chats {
                    continue;
                }
                let slug_name = f
                    .parent()
                    .and_then(|c| c.parent())
                    .and_then(|s| s.file_name())
                    .and_then(|n| n.to_str())
                    .unwrap_or("");
                if slug_name.eq_ignore_ascii_case("default") {
                    continue;
                }
                let json_sid = match f.extension().and_then(|e| e.to_str()) {
                    Some("json") => fs::read_to_string(&f)
                        .ok()
                        .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
                        .and_then(|v| {
                            v.get("sessionId")
                                .and_then(serde_json::Value::as_str)
                                .map(ToString::to_string)
                        })
                        .filter(|s| !s.trim().is_empty()),
                    Some("jsonl") => fs::read_to_string(&f)
                        .ok()
                        .and_then(|raw| {
                            raw.lines()
                                .find(|l| !l.trim().is_empty())
                                .and_then(|l| serde_json::from_str::<serde_json::Value>(l).ok())
                        })
                        .and_then(|v| {
                            v.get("sessionId")
                                .and_then(serde_json::Value::as_str)
                                .map(ToString::to_string)
                        })
                        .filter(|s| !s.trim().is_empty()),
                    _ => None,
                };
                if let Some(nid) = json_sid.or_else(|| {
                    f.file_stem()
                        .and_then(|s| s.to_str())
                        .map(|stem| stem.strip_prefix("session-").unwrap_or(stem).to_string())
                }) {
                    if nid.starts_with("mesh-") {
                        continue;
                    }
                    found.push(DiscoveredNativeSession {
                        harness_id: "gemini-cli".into(),
                        native_session_id: nid,
                        native_locator: f,
                    });
                }
            }
        }
        "opencode" => {
            let mut files = Vec::new();
            collect_files_with_ext(
                &home_root
                    .join(".local")
                    .join("share")
                    .join("opencode")
                    .join("storage")
                    .join("session"),
                "json",
                &mut files,
            );
            for f in files {
                if let Some(stem) = f.file_stem().and_then(|s| s.to_str()) {
                    found.push(DiscoveredNativeSession {
                        harness_id: "opencode".into(),
                        native_session_id: stem.to_string(),
                        native_locator: f,
                    });
                }
            }
        }
        "pi" => {
            let mut files = Vec::new();
            collect_files_with_ext(
                &home_root.join(".pi").join("agent").join("sessions"),
                "jsonl",
                &mut files,
            );
            for f in files {
                if let Some(stem) = f.file_stem().and_then(|s| s.to_str()) {
                    if fs::metadata(&f).map(|m| m.len()).unwrap_or(0) > 0 {
                        found.push(DiscoveredNativeSession {
                            harness_id: "pi".into(),
                            native_session_id: stem.to_string(),
                            native_locator: f,
                        });
                    }
                }
            }
        }
        "workbuddy" => {
            let wb_home = home_root.join(".workbuddy");
            let mut deleted_ids: std::collections::HashSet<String> =
                std::collections::HashSet::new();
            let wb_db = wb_home.join("workbuddy.db");
            if wb_db.is_file() {
                if let Ok(ro) = Connection::open_with_flags(
                    &wb_db,
                    OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
                ) {
                    let _ = ro.busy_timeout(std::time::Duration::from_millis(300));
                    if let Ok(mut stmt) =
                        ro.prepare("SELECT id FROM sessions WHERE deleted_at IS NOT NULL")
                    {
                        if let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(0)) {
                            for id in rows.flatten() {
                                deleted_ids.insert(id);
                            }
                        }
                    }
                }
            }
            let mut files = Vec::new();
            collect_files_with_ext(&wb_home.join("projects"), "jsonl", &mut files);
            for f in files {
                if let Some(stem) = f.file_stem().and_then(|s| s.to_str()) {
                    if deleted_ids.contains(stem) {
                        continue;
                    }
                    if fs::metadata(&f).map(|m| m.len()).unwrap_or(0) > 0 {
                        found.push(DiscoveredNativeSession {
                            harness_id: "workbuddy".into(),
                            native_session_id: stem.to_string(),
                            native_locator: f,
                        });
                    }
                }
            }
        }
        "t3code" | "t3-code" => {
            let db_path = home_root
                .join(".t3")
                .join("userdata")
                .join("statev2.sqlite");
            if db_path.is_file() {
                if let Ok(ro) = Connection::open_with_flags(
                    &db_path,
                    OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
                ) {
                    let mut scheduled_ephemeral: std::collections::HashSet<String> =
                        std::collections::HashSet::new();
                    let s_stmt_res = ro
                        .prepare(
                            "SELECT thread_id, COALESCE(thread_mode, '')
                             FROM scheduled_tasks WHERE thread_id IS NOT NULL",
                        )
                        .or_else(|_| {
                            ro.prepare(
                                "SELECT thread_id, COALESCE(session_mode, '')
                                 FROM scheduled_tasks WHERE thread_id IS NOT NULL",
                            )
                        });
                    if let Ok(mut s_stmt) = s_stmt_res {
                        if let Ok(rows) = s_stmt
                            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
                        {
                            for (stid, mode) in rows.flatten() {
                                if mode.is_empty() || mode == "fresh_session" {
                                    scheduled_ephemeral.insert(stid);
                                }
                            }
                        }
                    }
                    // Defer initial discovery of T3 Code threads that currently have an active
                    // run in flight so T3 Code commits its resolved `nativeThreadRef.nativeId`
                    // (replacing `pending:...`) before Nexus unifies T3 ↔ Claude/Codex/Antigravity!
                    // Also exclude settled, archived, deleted, subagent/delegated/mcp, and
                    // scheduled ephemeral threads so temporary sessions NEVER enter cross-harness sync!
                    let sql_with_runs =
                        "SELECT t.thread_id, t.archived_at, COALESCE(t.payload_json, '{}')
                         FROM orchestration_v2_projection_threads t
                         WHERE t.deleted_at IS NULL
                           AND t.archived_at IS NULL
                           AND NOT EXISTS (
                               SELECT 1 FROM orchestration_v2_projection_runs r
                               WHERE r.thread_id = t.thread_id
                                 AND r.status IN ('running', 'starting', 'queued', 'preparing')
                           )
                         ORDER BY t.thread_id ASC";
                    let sql_fallback = "SELECT thread_id, NULL, '{}' FROM orchestration_v2_projection_threads WHERE deleted_at IS NULL ORDER BY thread_id ASC";
                    let stmt_res = ro
                        .prepare(sql_with_runs)
                        .or_else(|_| ro.prepare(sql_fallback));
                    if let Ok(mut stmt) = stmt_res {
                        if let Ok(rows) = stmt.query_map([], |r| {
                            Ok((
                                r.get::<_, String>(0)?,
                                r.get::<_, Option<String>>(1)?,
                                r.get::<_, String>(2)?,
                            ))
                        }) {
                            for (tid, arch_col, pjson) in rows.flatten() {
                                if classify_t3_thread_exclusion(
                                    &tid,
                                    arch_col.as_deref(),
                                    None,
                                    &pjson,
                                    scheduled_ephemeral.contains(&tid),
                                )
                                .is_some()
                                {
                                    continue;
                                }
                                found.push(DiscoveredNativeSession {
                                    harness_id: "t3code".into(),
                                    native_session_id: tid,
                                    native_locator: db_path.clone(),
                                });
                            }
                        }
                    }
                }
            }
        }
        "claude-desktop-3p-chat" | "claude-desktop-3p-cowork" => {
            let sub = if harness == "claude-desktop-3p-chat" {
                "chat-sessions"
            } else {
                "local-agent-mode-sessions"
            };
            let dir = home_root.join(".claude-desktop").join(sub);
            if let Ok(rd) = fs::read_dir(&dir) {
                let mut kids: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
                kids.sort();
                for kid in kids {
                    if kid.is_dir() && kid.join("audit.jsonl").is_file() {
                        if let Some(name) = kid.file_name().and_then(|n| n.to_str()) {
                            found.push(DiscoveredNativeSession {
                                harness_id: harness.into(),
                                native_session_id: name.to_string(),
                                native_locator: kid,
                            });
                        }
                    }
                }
            }
        }
        "cursor" => {
            let candidates = [
                home_root
                    .join("Library")
                    .join("Application Support")
                    .join("Cursor")
                    .join("User")
                    .join("globalStorage")
                    .join("state.vscdb"),
                home_root
                    .join(".config")
                    .join("Cursor")
                    .join("User")
                    .join("globalStorage")
                    .join("state.vscdb"),
                home_root
                    .join(".cursor")
                    .join("globalStorage")
                    .join("state.vscdb"),
            ];
            for db_path in candidates {
                if !db_path.is_file() {
                    continue;
                }
                if let Ok(ro) = Connection::open_with_flags(
                    &db_path,
                    OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
                ) {
                    for tbl in ["cursorDiskKV", "ItemTable"] {
                        let sql = format!(
                            "SELECT key FROM {tbl} WHERE key LIKE 'composerData:%' ORDER BY key ASC"
                        );
                        if let Ok(mut stmt) = ro.prepare(&sql) {
                            if let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(0)) {
                                for k in rows.flatten() {
                                    if let Some(cid) = k.strip_prefix("composerData:") {
                                        found.push(DiscoveredNativeSession {
                                            harness_id: "cursor".into(),
                                            native_session_id: cid.to_string(),
                                            native_locator: db_path.clone(),
                                        });
                                    }
                                }
                            }
                            break;
                        }
                    }
                }
            }
        }
        "windsurf" => {
            let mut files = Vec::new();
            collect_files_with_ext(
                &home_root.join(".codeium").join("windsurf").join("cascade"),
                "json",
                &mut files,
            );
            for f in files {
                if let Some(stem) = f.file_stem().and_then(|s| s.to_str()) {
                    found.push(DiscoveredNativeSession {
                        harness_id: "windsurf".into(),
                        native_session_id: stem.to_string(),
                        native_locator: f,
                    });
                }
            }
        }
        "cline" | "roo" | "cline-roo" => {
            let tasks_dir = home_root.join(".cline").join("tasks");
            if let Ok(rd) = fs::read_dir(&tasks_dir) {
                let mut kids: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
                kids.sort();
                for kid in kids {
                    let hist = kid.join("api_conversation_history.json");
                    if hist.is_file() {
                        if let Some(tid) = kid.file_name().and_then(|n| n.to_str()) {
                            found.push(DiscoveredNativeSession {
                                harness_id: "cline-roo".into(),
                                native_session_id: tid.to_string(),
                                native_locator: hist,
                            });
                        }
                    }
                }
            }
        }
        "dsh" => {
            let mut files = Vec::new();
            collect_files_with_ext(
                &home_root.join(".dsh").join("sessions"),
                "jsonl",
                &mut files,
            );
            for f in files {
                if let Some(stem) = f.file_stem().and_then(|s| s.to_str()) {
                    found.push(DiscoveredNativeSession {
                        harness_id: "dsh".into(),
                        native_session_id: stem.to_string(),
                        native_locator: f,
                    });
                }
            }
        }
        "goose" => {
            let mut files = Vec::new();
            collect_files_with_ext(
                &home_root
                    .join(".local")
                    .join("share")
                    .join("goose")
                    .join("sessions"),
                "jsonl",
                &mut files,
            );
            for f in files {
                if let Some(stem) = f.file_stem().and_then(|s| s.to_str()) {
                    found.push(DiscoveredNativeSession {
                        harness_id: "goose".into(),
                        native_session_id: stem.to_string(),
                        native_locator: f,
                    });
                }
            }
        }
        "continue" => {
            let mut files = Vec::new();
            collect_files_with_ext(
                &home_root.join(".continue").join("sessions"),
                "json",
                &mut files,
            );
            for f in files {
                if let Some(stem) = f.file_stem().and_then(|s| s.to_str()) {
                    found.push(DiscoveredNativeSession {
                        harness_id: "continue".into(),
                        native_session_id: stem.to_string(),
                        native_locator: f,
                    });
                }
            }
        }
        "zed" => {
            let mut files = Vec::new();
            collect_files_with_ext(
                &home_root.join(".config").join("zed").join("threads"),
                "json",
                &mut files,
            );
            for f in files {
                if let Some(stem) = f.file_stem().and_then(|s| s.to_str()) {
                    found.push(DiscoveredNativeSession {
                        harness_id: "zed".into(),
                        native_session_id: stem.to_string(),
                        native_locator: f,
                    });
                }
            }
        }
        "aider" => {
            let mut files = Vec::new();
            collect_files_with_ext(&home_root.join(".aider").join("projects"), "md", &mut files);
            for f in files {
                if let Some(stem) = f.file_stem().and_then(|s| s.to_str()) {
                    let nid = stem.strip_suffix(".aider.chat.history").unwrap_or(stem);
                    found.push(DiscoveredNativeSession {
                        harness_id: "aider".into(),
                        native_session_id: nid.to_string(),
                        native_locator: f,
                    });
                }
            }
        }
        "kiro" => {
            let mut files = Vec::new();
            collect_files_with_ext(
                &home_root.join(".kiro").join("sessions").join("cli"),
                "jsonl",
                &mut files,
            );
            for f in files {
                if let Some(stem) = f.file_stem().and_then(|s| s.to_str()) {
                    found.push(DiscoveredNativeSession {
                        harness_id: "kiro".into(),
                        native_session_id: stem.to_string(),
                        native_locator: f,
                    });
                }
            }
        }
        "amp" => {
            let mut files = Vec::new();
            collect_files_with_ext(
                &home_root
                    .join(".local")
                    .join("share")
                    .join("amp")
                    .join("threads"),
                "json",
                &mut files,
            );
            for f in files {
                if let Some(stem) = f.file_stem().and_then(|s| s.to_str()) {
                    let nid = stem.strip_prefix("T-").unwrap_or(stem);
                    found.push(DiscoveredNativeSession {
                        harness_id: "amp".into(),
                        native_session_id: nid.to_string(),
                        native_locator: f,
                    });
                }
            }
        }
        "trae" => {
            let mut files = Vec::new();
            collect_files_with_ext(
                &home_root.join(".trae").join("trajectories"),
                "json",
                &mut files,
            );
            for f in files {
                if let Some(stem) = f.file_stem().and_then(|s| s.to_str()) {
                    found.push(DiscoveredNativeSession {
                        harness_id: "trae".into(),
                        native_session_id: stem.to_string(),
                        native_locator: f,
                    });
                }
            }
        }
        "warp" | "oz" | "warp-oz" => {
            let mut files = Vec::new();
            collect_files_with_ext(
                &home_root.join(".warp").join("sessions"),
                "json",
                &mut files,
            );
            for f in files {
                if let Some(stem) = f.file_stem().and_then(|s| s.to_str()) {
                    found.push(DiscoveredNativeSession {
                        harness_id: "warp-oz".into(),
                        native_session_id: stem.to_string(),
                        native_locator: f,
                    });
                }
            }
        }
        _ => {}
    }
    found
}

fn map_t3_driver_to_nexus_harness(driver: &str) -> Option<&'static str> {
    match driver.trim() {
        "claudeAgent" | "claude-code" | "claude" => Some("claude-code"),
        "codex" | "codex-cli" | "codex-app" => Some("codex"),
        "antigravity" | "antigravity-acp" => Some("antigravity-acp"),
        "gemini" | "gemini-cli" => Some("gemini-cli"),
        "pi" => Some("pi"),
        "opencode" => Some("opencode"),
        _ => None,
    }
}

const MIGRATE_T3_SOURCE_FORMATS: &[&str] = &[
    "antigravity_transcript",
    "codex_rollout",
    "codex_thread_history_sqlite",
    "claude_code_jsonl",
    "chatgpt_export",
    "antigravity_conv_db",
    "gemini_cli_session",
    "portable",
];

#[derive(Debug, Default)]
pub(crate) struct T3SessionLineage {
    /// `(harness_id, native_id) -> t3_thread_id` (read-only from `statev2.sqlite`)
    pub provider_to_t3: std::collections::HashMap<(String, String), String>,
    /// `t3_thread_id -> [(harness_id, native_id)]` ordered by `first_run_ordinal ASC`
    pub t3_to_providers: std::collections::HashMap<String, Vec<(String, String)>>,
    /// `t3_thread_id -> resolved canonical session ID`:
    /// 1) Migrated origin UUID (`uuid5` match against `existing_standalone_ids`), OR
    /// 2) Earliest pre-existing standalone peer (`claude-code` / `codex` / `gemini-cli`)!
    pub t3_to_canonical_id: std::collections::HashMap<String, String>,
    /// Reverse lookup `resolved_canon_sid -> t3_thread_id`
    pub canonical_to_t3: std::collections::HashMap<String, String>,
    /// T3 threads whose `t3_thread_id` cryptographically matched a migrated UUIDv5 origin
    pub t3_is_migrated_origin: std::collections::HashSet<String>,
    /// For non-migrated multi-provider T3 threads (e.g. Claude + Codex + Antigravity ACP),
    /// `(t3_thread_id, standalone_harness) -> preferred_existing_native_id` so each standalone
    /// harness updates its own pre-existing session in-place instead of creating duplicates!
    pub t3_harness_preferred_native_id: std::collections::HashMap<(String, String), String>,
    /// Clean human-readable thread titles from `orchestration_v2_projection_threads.title`
    pub t3_titles: std::collections::HashMap<String, String>,
    /// T3 Code delegated subagent / MCP helper threads (`thread:subagent:`, `thread:delegated-task:`,
    /// `thread:mcp:`, or non-null `lineage.parentThreadId`) that should NOT clutter top-level
    /// standalone harness sidebars!
    pub subagent_t3_ids: std::collections::HashSet<String>,
    /// T3 Code settled threads (auto-settled or user-settled: `settledAt != null` or `settledOverride == "settled"`)
    pub settled_t3_ids: std::collections::HashSet<String>,
    /// T3 Code archived threads (`archived_at IS NOT NULL` or `payload_json.archivedAt != null`)
    pub archived_t3_ids: std::collections::HashSet<String>,
    /// T3 Code deleted threads (`deleted_at IS NOT NULL` or `payload_json.deletedAt != null`)
    pub deleted_t3_ids: std::collections::HashSet<String>,
    /// T3 Code scheduled ephemeral threads (`scheduled_tasks` with `fresh_session` mode)
    pub scheduled_ephemeral_t3_ids: std::collections::HashSet<String>,
    /// Active (non-settled, non-archived, non-deleted, non-subagent, non-scheduled-ephemeral) T3 thread IDs
    pub active_t3_ids: std::collections::HashSet<String>,
    /// Reverse map of `native_id -> t3_thread_id` across all drivers for fast hook/GC checks
    pub native_id_to_t3: std::collections::HashMap<String, String>,
}

/// Classify whether a T3 Code thread should be excluded from cross-harness sync.
/// Returns `Some(reason)` for `"deleted" | "archived" | "subagent" | "settled" | "scheduled_ephemeral"`,
/// or `None` if it is an active, sync-eligible user thread.
pub(crate) fn classify_t3_thread_exclusion(
    tid: &str,
    archived_at_col: Option<&str>,
    deleted_at_col: Option<&str>,
    payload_json: &str,
    is_scheduled_ephemeral: bool,
) -> Option<&'static str> {
    let val = serde_json::from_str::<serde_json::Value>(payload_json).ok();
    let json_non_empty = |key: &str| -> bool {
        val.as_ref()
            .and_then(|v| v.get(key))
            .and_then(serde_json::Value::as_str)
            .map(|s| !s.trim().is_empty())
            .unwrap_or(false)
    };
    if deleted_at_col
        .map(|s| !s.trim().is_empty())
        .unwrap_or(false)
        || json_non_empty("deletedAt")
    {
        return Some("deleted");
    }
    if archived_at_col
        .map(|s| !s.trim().is_empty())
        .unwrap_or(false)
        || json_non_empty("archivedAt")
    {
        return Some("archived");
    }
    let is_subagent_id = tid.starts_with("thread:subagent:")
        || tid.starts_with("thread:delegated-task:")
        || tid.starts_with("thread:mcp:");
    let has_parent = val
        .as_ref()
        .and_then(|v| {
            v.pointer("/lineage/parentThreadId")
                .or_else(|| v.get("parentThreadId"))
                .and_then(serde_json::Value::as_str)
                .map(|s| !s.trim().is_empty())
        })
        .unwrap_or(false);
    if is_subagent_id || has_parent {
        return Some("subagent");
    }
    if is_scheduled_ephemeral {
        return Some("scheduled_ephemeral");
    }
    let settled_override = val
        .as_ref()
        .and_then(|v| v.get("settledOverride"))
        .and_then(serde_json::Value::as_str)
        .map(str::trim);
    let has_settled_at = json_non_empty("settledAt");
    let is_settled = settled_override == Some("settled")
        || (has_settled_at && settled_override != Some("active"));
    if is_settled {
        return Some("settled");
    }
    None
}

impl T3SessionLineage {
    pub fn excluded_reason_for_t3(&self, t3_tid: &str) -> Option<&'static str> {
        if self.deleted_t3_ids.contains(t3_tid) {
            Some("deleted")
        } else if self.archived_t3_ids.contains(t3_tid) {
            Some("archived")
        } else if self.subagent_t3_ids.contains(t3_tid) {
            Some("subagent")
        } else if self.scheduled_ephemeral_t3_ids.contains(t3_tid) {
            Some("scheduled_ephemeral")
        } else if self.settled_t3_ids.contains(t3_tid) {
            Some("settled")
        } else {
            None
        }
    }

    pub fn t3_id_for_provider<'a>(
        &'a self,
        harness_id: &str,
        native_id: &'a str,
    ) -> Option<&'a str> {
        if matches!(harness_id, "t3code" | "t3-code") {
            return Some(native_id);
        }
        let norm_h = match harness_id {
            "codex-cli" | "codex-app" => "codex",
            "claude-desktop" | "claude-desktop-3p-code" => "claude-code",
            "gemini" => "gemini-cli",
            other => other,
        };
        self.provider_to_t3
            .get(&(harness_id.to_string(), native_id.to_string()))
            .or_else(|| {
                self.provider_to_t3
                    .get(&(norm_h.to_string(), native_id.to_string()))
            })
            .or_else(|| self.canonical_to_t3.get(native_id))
            .or_else(|| self.native_id_to_t3.get(native_id))
            .map(String::as_str)
    }

    pub fn excluded_reason_for_provider(
        &self,
        harness_id: &str,
        native_id: &str,
    ) -> Option<&'static str> {
        let t3_tid = self.t3_id_for_provider(harness_id, native_id)?;
        self.excluded_reason_for_t3(t3_tid)
    }

    /// True if `native_or_canon_id` belongs to an active (non-settled, non-archived, non-deleted,
    /// non-subagent) T3 Code thread — protected unconditionally from GC pruning!
    pub fn is_protected_active_session(&self, native_or_canon_id: &str) -> bool {
        if self.active_t3_ids.contains(native_or_canon_id) {
            return true;
        }
        if let Some(t3_tid) = self
            .canonical_to_t3
            .get(native_or_canon_id)
            .or_else(|| self.native_id_to_t3.get(native_or_canon_id))
        {
            return self.active_t3_ids.contains(t3_tid);
        }
        false
    }

    pub fn preferred_native_id_for_harness(
        &self,
        canon_sid: &str,
        sibling_harness: &str,
    ) -> Option<&str> {
        let t3_tid = self.canonical_to_t3.get(canon_sid)?;
        if self.t3_is_migrated_origin.contains(t3_tid) {
            // Migrated UUIDv5 sessions unify ALL standalone harnesses onto the migrated origin UUID!
            return None;
        }
        let norm_h = match sibling_harness {
            "codex-cli" | "codex-app" => "codex",
            "claude-desktop" | "claude-desktop-3p-code" => "claude-code",
            "gemini" => "gemini-cli",
            other => other,
        };
        self.t3_harness_preferred_native_id
            .get(&(t3_tid.clone(), norm_h.to_string()))
            .map(String::as_str)
    }

    pub fn title_for_canon(&self, canon_sid: &str) -> Option<&str> {
        let t3_tid = self.canonical_to_t3.get(canon_sid)?;
        self.t3_titles
            .get(t3_tid)
            .map(String::as_str)
            .filter(|s| !s.trim().is_empty())
    }
}

/// Fast read-only lookup for live hooks (`nexus-hook` / `IngestJsonl`) so delegated/settled/archived/deleted
/// T3 Code provider runs are never bound into Nexus Memory in the first place.
pub(crate) fn lookup_t3_excluded_reason_for_native(
    home_root: &Path,
    harness_id: &str,
    native_id: &str,
) -> Option<&'static str> {
    let db_path = home_root
        .join(".t3")
        .join("userdata")
        .join("statev2.sqlite");
    if !db_path.is_file() || native_id.trim().is_empty() {
        return None;
    }
    let lineage = load_t3_session_lineage(home_root, &std::collections::HashSet::new());
    lineage.excluded_reason_for_provider(harness_id, native_id)
}

fn collect_existing_standalone_ids(
    home_root: &Path,
    all_discovered: &[DiscoveredNativeSession],
) -> std::collections::HashSet<String> {
    let mut ids = std::collections::HashSet::new();
    for item in all_discovered {
        if !matches!(
            item.harness_id.as_str(),
            "antigravity-acp" | "t3code" | "t3-code"
        ) && !item.native_session_id.starts_with("mesh-")
        {
            ids.insert(item.native_session_id.clone());
        }
    }
    // Include Codex `state_5.sqlite` IDs (covers older paginated sessions whose `.jsonl` was compressed!)
    let state5 = home_root.join(".codex").join("state_5.sqlite");
    if state5.is_file() {
        if let Ok(ro) = Connection::open_with_flags(
            &state5,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        ) {
            let _ = ro.busy_timeout(std::time::Duration::from_millis(250));
            if let Ok(mut stmt) = ro.prepare("SELECT id FROM threads WHERE id NOT LIKE 'mesh-%'") {
                if let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(0)) {
                    for id in rows.flatten() {
                        ids.insert(id);
                    }
                }
            }
        }
    }
    // Include standalone Antigravity `conversation_summaries.db` IDs
    let ag_sum = home_root
        .join(".gemini")
        .join("antigravity")
        .join("conversation_summaries.db");
    if ag_sum.is_file() {
        if let Ok(ro) = Connection::open_with_flags(
            &ag_sum,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        ) {
            let _ = ro.busy_timeout(std::time::Duration::from_millis(250));
            if let Ok(mut stmt) = ro.prepare(
                "SELECT conversation_id FROM conversation_summaries
                 WHERE conversation_id NOT LIKE 'mesh-%' AND COALESCE(killed, 0) = 0",
            ) {
                if let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(0)) {
                    for id in rows.flatten() {
                        ids.insert(id);
                    }
                }
            }
        }
    }
    ids
}

/// Strictly READ-ONLY inspection of `~/.t3/userdata/statev2.sqlite` (`SQLITE_OPEN_READ_ONLY`,
/// zero writes ever!) to unify:
/// 1. T3 Code threads that took over an older pre-existing session migrated via deterministic UUIDv5
///    (`uuid5(NAMESPACE_URL, "nexus-t3code:<fmt>:<orig_id>:<branch>")`);
/// 2. Multi-provider T3 Code threads (e.g. Antigravity ACP + Codex + Claude Code peers) into ONE
///    canonical session with zero duplicate standalone sessions and the authentic T3 thread title!
pub(crate) fn load_t3_session_lineage(
    home_root: &Path,
    existing_standalone_ids: &std::collections::HashSet<String>,
) -> T3SessionLineage {
    let mut lineage = T3SessionLineage::default();
    let db_path = home_root
        .join(".t3")
        .join("userdata")
        .join("statev2.sqlite");
    if !db_path.is_file() {
        return lineage;
    }
    let Ok(ro) = Connection::open_with_flags(
        &db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    ) else {
        return lineage;
    };
    let _ = ro.busy_timeout(std::time::Duration::from_millis(250));

    // 0. Read scheduled_tasks ephemeral thread IDs (`fresh_session` via `thread_mode` or legacy `session_mode`)
    let mut scheduled_ephemeral: std::collections::HashSet<String> =
        std::collections::HashSet::new();
    let s_stmt_res = ro
        .prepare(
            "SELECT thread_id, COALESCE(thread_mode, '')
             FROM scheduled_tasks WHERE thread_id IS NOT NULL",
        )
        .or_else(|_| {
            ro.prepare(
                "SELECT thread_id, COALESCE(session_mode, '')
                 FROM scheduled_tasks WHERE thread_id IS NOT NULL",
            )
        });
    if let Ok(mut s_stmt) = s_stmt_res {
        if let Ok(rows) =
            s_stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
        {
            for (stid, mode) in rows.flatten() {
                if mode.is_empty() || mode == "fresh_session" {
                    scheduled_ephemeral.insert(stid);
                }
            }
        }
    }

    // 1. Read ALL thread IDs (including settled, archived, and deleted!) so we can both
    //    unify active sessions AND exclude/converge settled, archived, deleted, or ephemeral ones.
    let mut uuid5_t3_ids: std::collections::HashSet<String> = std::collections::HashSet::new();
    let thread_sql_full = "SELECT thread_id, COALESCE(title, ''), archived_at, deleted_at, COALESCE(payload_json, '{}')
                           FROM orchestration_v2_projection_threads";
    let thread_sql_fb = "SELECT thread_id, COALESCE(title, ''), NULL, deleted_at, '{}'
                         FROM orchestration_v2_projection_threads";
    let t_stmt_res = ro
        .prepare(thread_sql_full)
        .or_else(|_| ro.prepare(thread_sql_fb));
    if let Ok(mut stmt) = t_stmt_res {
        if let Ok(rows) = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, Option<String>>(3)?,
                r.get::<_, String>(4)?,
            ))
        }) {
            for (tid, title, arch_col, del_col, pjson) in rows.flatten() {
                match classify_t3_thread_exclusion(
                    &tid,
                    arch_col.as_deref(),
                    del_col.as_deref(),
                    &pjson,
                    scheduled_ephemeral.contains(&tid),
                ) {
                    Some("deleted") => {
                        lineage.deleted_t3_ids.insert(tid.clone());
                    }
                    Some("archived") => {
                        lineage.archived_t3_ids.insert(tid.clone());
                    }
                    Some("subagent") => {
                        lineage.subagent_t3_ids.insert(tid.clone());
                    }
                    Some("scheduled_ephemeral") => {
                        lineage.scheduled_ephemeral_t3_ids.insert(tid.clone());
                    }
                    Some("settled") => {
                        lineage.settled_t3_ids.insert(tid.clone());
                    }
                    _ => {
                        lineage.active_t3_ids.insert(tid.clone());
                    }
                }
                let clean_t = title.trim();
                if !clean_t.is_empty() && !is_valid_uuid(clean_t) {
                    lineage.t3_titles.insert(tid.clone(), clean_t.to_string());
                }
                if tid.len() == 36 && tid.as_bytes().get(14) == Some(&b'5') {
                    uuid5_t3_ids.insert(tid);
                }
            }
        }
    }

    // 2. Read provider thread links ordered by `first_run_ordinal ASC` (falling back to `rowid ASC`)
    let pt_sql_ord = "SELECT thread_id, provider, payload_json
                      FROM orchestration_v2_projection_provider_threads
                      WHERE thread_id IS NOT NULL
                      ORDER BY COALESCE(first_run_ordinal, 999999) ASC, rowid ASC";
    let pt_sql_fb = "SELECT thread_id, provider, payload_json
                     FROM orchestration_v2_projection_provider_threads
                     WHERE thread_id IS NOT NULL
                     ORDER BY rowid ASC";
    let stmt_res = ro.prepare(pt_sql_ord).or_else(|_| ro.prepare(pt_sql_fb));
    if let Ok(mut stmt) = stmt_res {
        if let Ok(rows) = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        }) {
            for (t3_tid, provider_col, pjson) in rows.flatten() {
                let Ok(val) = serde_json::from_str::<serde_json::Value>(&pjson) else {
                    continue;
                };
                let nref = val.get("nativeThreadRef");
                let driver = nref
                    .and_then(|v| v.get("driver"))
                    .and_then(serde_json::Value::as_str)
                    .or_else(|| val.get("driver").and_then(serde_json::Value::as_str))
                    .unwrap_or(&provider_col);
                let Some(harness) = map_t3_driver_to_nexus_harness(driver) else {
                    continue;
                };
                let Some(native_id) = nref
                    .and_then(|v| v.get("nativeId"))
                    .and_then(serde_json::Value::as_str)
                    .filter(|s| !s.trim().is_empty() && !s.starts_with("pending:"))
                else {
                    continue;
                };
                let key = (harness.to_string(), native_id.to_string());
                lineage.provider_to_t3.insert(key.clone(), t3_tid.clone());
                lineage
                    .native_id_to_t3
                    .entry(native_id.to_string())
                    .or_insert_with(|| t3_tid.clone());
                let entry = lineage.t3_to_providers.entry(t3_tid).or_default();
                if !entry.contains(&key) {
                    entry.push(key);
                }
            }
        }
    }

    // 3. Deterministic UUIDv5 reverse-matching: link migrated T3 threads directly back to their
    //    exact pre-existing standalone session UUID (`orig_id`)!
    if !uuid5_t3_ids.is_empty() {
        let mut sorted_oids: Vec<&String> = existing_standalone_ids.iter().collect();
        sorted_oids.sort();
        for oid in sorted_oids {
            if lineage.canonical_to_t3.contains_key(oid) {
                continue;
            }
            'fmt_loop: for fmt in MIGRATE_T3_SOURCE_FORMATS {
                for branch_idx in 1..=2 {
                    let candidate_t3 =
                        uuid5_namespace_url(&format!("nexus-t3code:{fmt}:{oid}:{branch_idx}"));
                    if uuid5_t3_ids.contains(&candidate_t3)
                        && !lineage.t3_to_canonical_id.contains_key(&candidate_t3)
                    {
                        lineage
                            .t3_to_canonical_id
                            .insert(candidate_t3.clone(), oid.clone());
                        lineage
                            .canonical_to_t3
                            .insert(oid.clone(), candidate_t3.clone());
                        lineage.t3_is_migrated_origin.insert(candidate_t3);
                        break 'fmt_loop;
                    }
                }
            }
        }
    }

    // 4. For native (non-migrated) multi-provider T3 threads, unify onto the earliest pre-existing
    //    standalone peer (`claude-code`, `codex`, `gemini-cli`) and record per-harness preferred IDs!
    let mut t3_ids: Vec<String> = lineage.t3_to_providers.keys().cloned().collect();
    t3_ids.sort();
    for t3_tid in t3_ids {
        if lineage.t3_is_migrated_origin.contains(&t3_tid) {
            continue;
        }
        let Some(peers) = lineage.t3_to_providers.get(&t3_tid).cloned() else {
            continue;
        };
        let mut chosen_canon: Option<String> = None;
        for (ph, pnid) in &peers {
            if ph == "antigravity-acp" {
                continue;
            }
            if existing_standalone_ids.contains(pnid) {
                lineage
                    .t3_harness_preferred_native_id
                    .entry((t3_tid.clone(), ph.clone()))
                    .or_insert_with(|| pnid.clone());
                if chosen_canon.is_none() {
                    chosen_canon = Some(pnid.clone());
                }
            }
        }
        if let Some(canon) = chosen_canon {
            lineage
                .t3_to_canonical_id
                .insert(t3_tid.clone(), canon.clone());
            lineage.canonical_to_t3.entry(canon).or_insert(t3_tid);
        } else if let Some((_, first_acp_id)) = peers.iter().find(|(ph, _)| ph == "antigravity-acp")
        {
            // Single-provider new T3 Antigravity ACP thread: map its ACP UUID -> t3_tid so
            // it adopts the clean human T3 thread title (`t3_titles`)!
            lineage
                .canonical_to_t3
                .entry(first_acp_id.clone())
                .or_insert(t3_tid);
        }
    }

    lineage
}

impl EventStore {
    /// Register a Session Watch Mesh covering up to all 8 Tier-1 clients for zero-bind live auto-discovery!
    #[allow(clippy::too_many_arguments)]
    pub fn register_session_watch_mesh(
        &mut self,
        mesh_id: &str,
        home_root: &Path,
        project_root: Option<&Path>,
        project_id: &str,
        harnesses: &[String],
        auto_project_siblings: bool,
        now_ms: i64,
    ) -> Result<SessionWatchMesh, StoreError> {
        let home_str = home_root.to_string_lossy().into_owned();
        let proj_str = project_root.map(|p| p.to_string_lossy().into_owned());
        let h_json = serde_json::to_string(harnesses).unwrap_or_else(|_| "[]".into());
        self.conn.execute(
            "INSERT INTO session_watch_roots(
                mesh_id, home_root, project_root, project_id, harnesses_json, auto_project_siblings, updated_at_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(mesh_id) DO UPDATE SET
                home_root = excluded.home_root,
                project_root = excluded.project_root,
                project_id = excluded.project_id,
                harnesses_json = excluded.harnesses_json,
                auto_project_siblings = excluded.auto_project_siblings,
                updated_at_ms = excluded.updated_at_ms",
            params![
                mesh_id,
                home_str,
                proj_str,
                project_id,
                h_json,
                if auto_project_siblings { 1 } else { 0 },
                now_ms
            ],
        )?;
        Ok(SessionWatchMesh {
            mesh_id: mesh_id.into(),
            home_root: home_str,
            project_root: proj_str,
            project_id: project_id.into(),
            harnesses: harnesses.to_vec(),
            auto_project_siblings,
            min_mtime_ms: 0,
            updated_at_ms: now_ms,
        })
    }

    /// Set a `min_mtime_ms` cutoff on a session watch mesh so dormant ancient historical sessions
    /// older than `min_mtime_ms` are skipped until resumed/modified, preventing sidebar explosion
    /// while live-syncing every recent, active, new, and future-resumed session!
    pub fn set_session_watch_mesh_min_mtime(
        &mut self,
        mesh_id: &str,
        min_mtime_ms: i64,
    ) -> Result<(), StoreError> {
        self.conn.execute(
            "UPDATE session_watch_roots SET min_mtime_ms = ?1 WHERE mesh_id = ?2",
            params![min_mtime_ms, mesh_id],
        )?;
        Ok(())
    }

    pub fn list_session_watch_meshes(&self) -> Result<Vec<SessionWatchMesh>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT mesh_id, home_root, project_root, project_id, harnesses_json, auto_project_siblings, min_mtime_ms, updated_at_ms
             FROM session_watch_roots ORDER BY mesh_id ASC",
        )?;
        let rows = stmt.query_map([], |r| {
            let hjson: String = r.get(4)?;
            let ap: i64 = r.get(5)?;
            Ok(SessionWatchMesh {
                mesh_id: r.get(0)?,
                home_root: r.get(1)?,
                project_root: r.get(2)?,
                project_id: r.get(3)?,
                harnesses: serde_json::from_str(&hjson).unwrap_or_default(),
                auto_project_siblings: ap != 0,
                min_mtime_ms: r.get(6)?,
                updated_at_ms: r.get(7)?,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn unregister_session_watch_mesh(&mut self, mesh_id: &str) -> Result<usize, StoreError> {
        let n = self.conn.execute(
            "DELETE FROM session_watch_roots WHERE mesh_id = ?1",
            [mesh_id],
        )?;
        Ok(n)
    }

    fn lookup_bound_canonical_session_id(
        &self,
        harness_id: &str,
        native_session_id: &str,
    ) -> Result<Option<String>, StoreError> {
        self.conn
            .query_row(
                "SELECT session_id FROM harness_session_bindings
                 WHERE harness_id = ?1 AND native_session_id = ?2",
                params![harness_id, native_session_id],
                |r| r.get(0),
            )
            .optional()
            .map_err(StoreError::from)
    }

    fn is_native_session_bound(
        &self,
        harness_id: &str,
        native_session_id: &str,
    ) -> Result<bool, StoreError> {
        Ok(self
            .lookup_bound_canonical_session_id(harness_id, native_session_id)?
            .is_some())
    }

    #[allow(clippy::too_many_arguments)]
    fn ensure_mesh_project_and_missing_siblings(
        &mut self,
        mesh: &SessionWatchMesh,
        home_root: &Path,
        canon_sid: &str,
        source_harness: &str,
        lineage: &T3SessionLineage,
        reproject_stale_existing: bool,
        now_ms: i64,
        probe: &dyn ProcessLivenessProbe,
        report: &mut MeshDiscoveryReport,
    ) -> Result<(), StoreError> {
        let head_seq = self.session_head_sequence(canon_sid)?;
        if head_seq == 0 {
            return Ok(());
        }
        // Never project siblings for a session while an active exclusive write lock is held
        // (e.g. a brand-new T3 Code → Claude turn mid-flight before `nativeThreadRef` commits!).
        let active_lease = {
            let tx = self
                .conn
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            let holder = crate::coordinator::reap_and_promote_in_tx(&tx, canon_sid, now_ms, probe)?;
            tx.commit()?;
            holder
        };
        if active_lease.is_some() {
            return Ok(());
        }

        let meta = self.session_metadata(canon_sid)?;
        let raw_ws_cwd = meta
            .as_ref()
            .and_then(|m| m.workspace_cwd.clone())
            .filter(|s| !s.trim().is_empty() && s != ".")
            .or_else(|| mesh.project_root.clone())
            .unwrap_or_else(|| mesh.home_root.clone());
        let ws_cwd = {
            let c = resolve_git_worktree_main_root(&raw_ws_cwd);
            if c.is_empty() {
                let fb = canonicalize_workspace_cwd(&raw_ws_cwd);
                if fb.is_empty() {
                    raw_ws_cwd
                } else {
                    fb
                }
            } else {
                c
            }
        };
        let proj_slug = project_slug_from_cwd(&ws_cwd, &mesh.project_id);
        let canon_home_str = canonicalize_workspace_cwd(&mesh.home_root);
        let ws_is_real_project = !ws_cwd.trim().is_empty()
            && ws_cwd != "."
            && ws_cwd != mesh.home_root
            && ws_cwd != canon_home_str;
        let proj_id = if !mesh.project_id.trim().is_empty()
            && !mesh.project_id.eq_ignore_ascii_case("default")
        {
            mesh.project_id.clone()
        } else if ws_is_real_project {
            // Look up an existing `projects` row matching `canonical_root_path == ws_cwd` first.
            // If legacy v1.4.1 clobbered the catch-all `"default"` row with this repo's path,
            // relocate `"default"` back to `canon_home_str` so `UNIQUE(canonical_root_path)`
            // never blocks assigning a clean deterministic per-workspace UUIDv5!
            let existing_pid: Option<String> = self
                .conn
                .query_row(
                    "SELECT project_id FROM projects WHERE canonical_root_path = ?1 LIMIT 1",
                    [&ws_cwd],
                    |r| r.get::<_, String>(0),
                )
                .optional()
                .ok()
                .flatten();
            match existing_pid {
                Some(pid) if !pid.eq_ignore_ascii_case("default") => pid,
                Some(_) => {
                    let fallback_default_root = if self
                        .conn
                        .query_row(
                            "SELECT 1 FROM projects WHERE canonical_root_path = ?1 AND project_id != 'default' LIMIT 1",
                            [&canon_home_str],
                            |_| Ok(1i64),
                        )
                        .optional()
                        .ok()
                        .flatten()
                        .is_none()
                    {
                        canon_home_str.clone()
                    } else {
                        "default://workspace".to_string()
                    };
                    let _ = self.conn.execute(
                        "UPDATE projects SET canonical_root_path = ?1, title = 'default', updated_at_ms = ?2
                         WHERE project_id = 'default'",
                        params![fallback_default_root, now_ms],
                    );
                    uuid5_namespace_url(&format!("nms-project:{ws_cwd}"))
                }
                None => uuid5_namespace_url(&format!("nms-project:{ws_cwd}")),
            }
        } else if !mesh.project_id.trim().is_empty() {
            self.conn
                .query_row(
                    "SELECT project_id FROM projects WHERE canonical_root_path = ?1 LIMIT 1",
                    [&ws_cwd],
                    |r| r.get::<_, String>(0),
                )
                .optional()
                .ok()
                .flatten()
                .unwrap_or_else(|| mesh.project_id.clone())
        } else {
            proj_slug.clone()
        };
        if meta
            .as_ref()
            .and_then(|m| m.project_id.as_deref())
            .map(|p| p.is_empty() || (p == "default" && proj_id != "default"))
            .unwrap_or(true)
            || meta
                .as_ref()
                .and_then(|m| m.workspace_cwd.as_deref())
                .map(|w| w != ws_cwd)
                .unwrap_or(false)
        {
            let proj_title = Path::new(&ws_cwd)
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or(&proj_id)
                .to_string();
            if self
                .upsert_project(&proj_id, &ws_cwd, &proj_title, None, now_ms)
                .is_ok()
            {
                let _ = self.assign_session_project(canon_sid, &proj_id, Some(&ws_cwd), now_ms);
                report.projects_auto_registered += 1;
            }
        }

        if !mesh.auto_project_siblings {
            return Ok(());
        }

        // Project native provider harnesses (Claude Code / Codex) BEFORE T3 Code so that
        // `project_to_t3code` immediately links `orchestration_v2_projection_provider_threads`
        // to the freshly projected native Claude/Codex UUID for zero-token native resume!
        let mut ordered_siblings: Vec<&String> = mesh.harnesses.iter().collect();
        ordered_siblings.sort_by_key(|h| {
            if matches!(h.as_str(), "t3code" | "t3-code") {
                1u8
            } else {
                0u8
            }
        });

        for sibling_h in ordered_siblings {
            if sibling_h == source_harness || sibling_h == "antigravity-acp" {
                continue;
            }
            if crate::adapters_tier2::is_experimental_tier_c_write_harness(sibling_h)
                && !crate::runtime_guards::is_experimental_tier_c_write_allowed(home_root)
            {
                continue;
            }
            if let Some(existing_b) = self.get_binding(canon_sid, sibling_h)? {
                if !reproject_stale_existing
                    || existing_b.sync_mode == "read_only_source"
                    || existing_b.projected_sequence >= head_seq
                {
                    continue;
                }
                let raw_loc = existing_b
                    .native_locator
                    .split('#')
                    .next()
                    .unwrap_or(&existing_b.native_locator);
                let sib_path = PathBuf::from(raw_loc);
                let extra_home = if matches!(
                    sibling_h.as_str(),
                    "claude-desktop" | "claude-desktop-3p-code"
                ) {
                    Some(home_root.to_path_buf())
                } else {
                    infer_extra_home_from_locator(sibling_h, &existing_b.native_locator)
                };
                if let Ok(crate::runtime_guards::GuardedProjectOutcome::Projected { .. }) = self
                    .project_harness_session_guarded(
                        canon_sid,
                        sibling_h,
                        &existing_b.native_session_id,
                        &sib_path,
                        extra_home.as_deref(),
                        &ws_cwd,
                        now_ms,
                        &crate::runtime_guards::OsGuiProcessProbe,
                    )
                {
                    report.sibling_projections_created += 1;
                    if let Some(fresh_sib) = self.get_binding(canon_sid, sibling_h)? {
                        crate::watcher::prime_binding_cursor_pub(self, &fresh_sib, now_ms);
                    }
                }
                continue;
            }
            let target_id_base = lineage
                .preferred_native_id_for_harness(canon_sid, sibling_h)
                .unwrap_or(canon_sid);
            let (sib_native_id, sib_path, extra_home) = if matches!(
                sibling_h.as_str(),
                "claude-desktop" | "claude-desktop-3p-code"
            ) {
                if let Some(cc_b) = self.get_binding(canon_sid, "claude-code")? {
                    (
                        cc_b.native_session_id.clone(),
                        PathBuf::from(&cc_b.native_locator),
                        Some(home_root.to_path_buf()),
                    )
                } else {
                    let claude_uuid = if is_valid_uuid(target_id_base) {
                        target_id_base.to_string()
                    } else {
                        deterministic_uuid_v4(&format!("claude:{target_id_base}"))
                    };
                    let Some((p, eh)) = derive_sibling_target_paths(
                        home_root,
                        sibling_h,
                        &claude_uuid,
                        &ws_cwd,
                        &proj_slug,
                    ) else {
                        continue;
                    };
                    (claude_uuid, p, eh)
                }
            } else if sibling_h == "claude-code" {
                let claude_uuid = if is_valid_uuid(target_id_base) {
                    target_id_base.to_string()
                } else {
                    deterministic_uuid_v4(&format!("claude:{target_id_base}"))
                };
                let Some((p, eh)) = derive_sibling_target_paths(
                    home_root,
                    sibling_h,
                    &claude_uuid,
                    &ws_cwd,
                    &proj_slug,
                ) else {
                    continue;
                };
                (claude_uuid, p, eh)
            } else if sibling_h == "antigravity" {
                let ag_uuid = if is_valid_uuid(target_id_base) {
                    target_id_base.to_string()
                } else {
                    deterministic_uuid_v4(&format!("antigravity:{target_id_base}"))
                };
                let Some((p, eh)) = derive_sibling_target_paths(
                    home_root, sibling_h, &ag_uuid, &ws_cwd, &proj_slug,
                ) else {
                    continue;
                };
                (ag_uuid, p, eh)
            } else if matches!(sibling_h.as_str(), "codex" | "codex-cli" | "codex-app") {
                let codex_uuid = if is_valid_uuid(target_id_base) {
                    target_id_base.to_string()
                } else {
                    deterministic_uuid_v4(&format!("codex:{target_id_base}"))
                };
                let Some((p, eh)) = derive_sibling_target_paths(
                    home_root,
                    sibling_h,
                    &codex_uuid,
                    &ws_cwd,
                    &proj_slug,
                ) else {
                    continue;
                };
                (codex_uuid, p, eh)
            } else {
                let Some((p, eh)) = derive_sibling_target_paths(
                    home_root,
                    sibling_h,
                    target_id_base,
                    &ws_cwd,
                    &proj_slug,
                ) else {
                    continue;
                };
                (target_id_base.to_string(), p, eh)
            };
            if let Ok(crate::runtime_guards::GuardedProjectOutcome::Projected { .. }) = self
                .project_harness_session_guarded(
                    canon_sid,
                    sibling_h,
                    &sib_native_id,
                    &sib_path,
                    extra_home.as_deref(),
                    &ws_cwd,
                    now_ms,
                    &crate::runtime_guards::OsGuiProcessProbe,
                )
            {
                report.sibling_projections_created += 1;
                if let Some(fresh_sib) = self.get_binding(canon_sid, sibling_h)? {
                    crate::watcher::prime_binding_cursor_pub(self, &fresh_sib, now_ms);
                }
            }
        }
        Ok(())
    }

    /// Scan all registered `session_watch_roots` for newly created native sessions across all registered
    /// clients, auto-ingest them, auto-register their Project, and auto-project to every sibling client!
    pub fn run_session_mesh_discovery_pass(
        &mut self,
        now_ms: i64,
        probe: &dyn ProcessLivenessProbe,
    ) -> Result<MeshDiscoveryReport, StoreError> {
        let mut report = MeshDiscoveryReport::default();
        let meshes = self.list_session_watch_meshes()?;

        for mesh in meshes {
            report.meshes_checked += 1;
            let home_root = PathBuf::from(&mesh.home_root);
            if !home_root.is_dir() {
                continue;
            }
            // Live Projects & Section Groups sync across Codex, Antigravity, and T3 Code (RO)
            self.sync_live_projects_and_sections_for_home(&home_root, now_ms);
            // One-time safe rich-fidelity backfill + canonical tool-pairing hygiene
            let _ = self.backfill_rich_fidelity_epoch_v2(&home_root, now_ms, probe);
            let _ = self.repair_canonical_tool_pairing_epoch_v1(&home_root, now_ms);
            let mesh_has_t3 = mesh
                .harnesses
                .iter()
                .any(|h| matches!(h.as_str(), "t3code" | "t3-code"));
            let t3_db_path = home_root
                .join(".t3")
                .join("userdata")
                .join("statev2.sqlite");
            let t3_updated_ms: std::collections::HashMap<String, i64> =
                if mesh_has_t3 && mesh.min_mtime_ms > 0 {
                    load_t3_thread_updated_ms(&t3_db_path)
                } else {
                    std::collections::HashMap::new()
                };

            // Pre-collect discovered items across all harnesses in this mesh so linked T3 ↔ provider
            // transcripts and migrated UUIDv5 origins can be unified onto ONE canonical session!
            let mut all_discovered: Vec<DiscoveredNativeSession> = Vec::new();
            let mut by_key: std::collections::HashMap<(String, String), PathBuf> =
                std::collections::HashMap::new();
            for harness in &mesh.harnesses {
                for item in discover_harness_sessions(&home_root, harness) {
                    by_key.insert(
                        (item.harness_id.clone(), item.native_session_id.clone()),
                        item.native_locator.clone(),
                    );
                    all_discovered.push(item);
                }
            }

            // Strictly READ-ONLY T3 Code lineage inspection (runs even when `mesh_has_t3 == false`,
            // NEVER writes a byte to `~/.t3/userdata/statev2.sqlite`) so T3 Code takeovers of older
            // migrated sessions and multi-provider T3 threads update original sessions in-place!
            let existing_standalone_ids =
                collect_existing_standalone_ids(&home_root, &all_discovered);
            let lineage = load_t3_session_lineage(&home_root, &existing_standalone_ids);

            // Process active T3 `antigravity-acp` continuations of pre-existing origins FIRST so
            // they bind onto the pre-existing origin UUID and non-destructively append ONLY new
            // continuation turns onto original native history (zero duplication even at min_mtime=0!).
            all_discovered.sort_by_key(|item| {
                if item.harness_id == "antigravity-acp" {
                    let resolves_existing = lineage
                        .provider_to_t3
                        .get(&(item.harness_id.clone(), item.native_session_id.clone()))
                        .and_then(|t3| lineage.t3_to_canonical_id.get(t3))
                        .is_some();
                    if resolves_existing {
                        0u8
                    } else {
                        1u8
                    }
                } else {
                    1u8
                }
            });

            for item in all_discovered {
                // Skip ANY T3 Code settled, archived, deleted, delegated/subagent/mcp, or
                // scheduled-ephemeral session — EVEN if already bound earlier by `nexus-hook`!
                // Lifecycle convergence will cleanly detach/clean it instead of propagating siblings.
                if lineage
                    .excluded_reason_for_provider(&item.harness_id, &item.native_session_id)
                    .is_some()
                {
                    continue;
                }
                if self.is_native_session_bound(&item.harness_id, &item.native_session_id)? {
                    if let Ok(canon_sid) =
                        self.resolve_canonical_session_id(&item.harness_id, &item.native_session_id)
                    {
                        // Codex segmented rollouts (`<id1>_<id2>.jsonl`) or Gemini CLI `.json -> .jsonl`
                        // can move a session onto a newer transcript path sharing the SAME native ID —
                        // rebind `native_locator` cleanly in-place!
                        let should_rebind_locator = (item.harness_id == "gemini-cli"
                            && item.native_locator.extension().and_then(|e| e.to_str())
                                == Some("jsonl"))
                            || (item.harness_id == "codex"
                                && item.native_locator.extension().and_then(|e| e.to_str())
                                    == Some("jsonl"))
                            || (item.harness_id == "antigravity"
                                && item.native_locator.extension().and_then(|e| e.to_str())
                                    == Some("db"));
                        if should_rebind_locator {
                            if let Ok(Some(existing)) =
                                self.get_binding(&canon_sid, &item.harness_id)
                            {
                                let new_loc = item.native_locator.to_string_lossy();
                                if existing.native_locator != new_loc {
                                    let _ = self.bind_harness_session(
                                        &canon_sid,
                                        &item.harness_id,
                                        &item.native_session_id,
                                        &new_loc,
                                        &existing.sync_mode,
                                        now_ms,
                                    );
                                }
                            }
                        }
                        // Unify ALL non-`t3code` provider peers (e.g. `antigravity-acp` <-> `codex`
                        // <-> `claude-code`) belonging to the SAME T3 Code thread onto ONE canonical
                        // session even when `mesh_has_t3 == false` (strictly read-only on `statev2.sqlite`!).
                        if let Some(t3_tid) = if item.harness_id == "t3code" {
                            Some(item.native_session_id.clone())
                        } else {
                            lineage
                                .provider_to_t3
                                .get(&(item.harness_id.clone(), item.native_session_id.clone()))
                                .cloned()
                        } {
                            if let Some(peers) = lineage.t3_to_providers.get(&t3_tid) {
                                for (ph, pnid) in peers {
                                    if ph == &item.harness_id {
                                        continue;
                                    }
                                    if self.get_binding(&canon_sid, ph)?.is_none() {
                                        if let Some(ploc) = by_key.get(&(ph.clone(), pnid.clone()))
                                        {
                                            let bind_mode = if ph == "antigravity-acp" {
                                                "read_only_source"
                                            } else {
                                                "cow_mirror"
                                            };
                                            let _ = self.bind_harness_session(
                                                &canon_sid,
                                                ph,
                                                pnid,
                                                &ploc.to_string_lossy(),
                                                bind_mode,
                                                now_ms,
                                            );
                                            let _ = self.ingest_jsonl_delta(
                                                &canon_sid, ph, pnid, ploc, None, now_ms, probe,
                                            );
                                            if let Some(pb) = self.get_binding(&canon_sid, ph)? {
                                                crate::watcher::prime_binding_cursor_pub(
                                                    self, &pb, now_ms,
                                                );
                                            }
                                        }
                                    }
                                }
                            }
                            if mesh_has_t3
                                && item.harness_id != "t3code"
                                && t3_db_path.is_file()
                                && self.get_binding(&canon_sid, "t3code")?.is_none()
                            {
                                let t3_loc = format!("{}#thread={t3_tid}", t3_db_path.display());
                                let _ = self.bind_harness_session(
                                    &canon_sid,
                                    "t3code",
                                    &t3_tid,
                                    &t3_loc,
                                    "cow_mirror",
                                    now_ms,
                                );
                                let _ = self.ingest_jsonl_delta(
                                    &canon_sid,
                                    "t3code",
                                    &t3_tid,
                                    &t3_db_path,
                                    None,
                                    now_ms,
                                    probe,
                                );
                                if let Some(tb) = self.get_binding(&canon_sid, "t3code")? {
                                    crate::watcher::prime_binding_cursor_pub(self, &tb, now_ms);
                                }
                            }
                        }
                        // If a session was bound directly by `nexus-hook Stop` before mesh
                        // discovery ran, ensure its Project & missing mesh siblings are created!
                        let _ = self.ensure_mesh_project_and_missing_siblings(
                            &mesh,
                            &home_root,
                            &canon_sid,
                            &item.harness_id,
                            &lineage,
                            false,
                            now_ms,
                            probe,
                            &mut report,
                        );
                    }
                    continue;
                }

                let item_t3_tid = lineage
                    .t3_id_for_provider(&item.harness_id, &item.native_session_id)
                    .map(ToString::to_string);
                if item_t3_tid
                    .as_deref()
                    .and_then(|t3| lineage.excluded_reason_for_t3(t3))
                    .is_some()
                {
                    continue;
                }
                let item_lineage_canon = item_t3_tid
                    .as_deref()
                    .and_then(|t3| lineage.t3_to_canonical_id.get(t3))
                    .cloned();

                // Guard: skip secondary/transient T3-spawned standalone peer threads (e.g. an empty
                // Codex peer created after switching providers on a migrated session that already
                // owns its pre-existing Codex origin UUID!) so they NEVER spawn duplicates or hijack
                // the authoritative standalone harness binding.
                if !matches!(
                    item.harness_id.as_str(),
                    "antigravity-acp" | "t3code" | "t3-code"
                ) {
                    if let (Some(ref t3_tid), Some(ref resolved_canon)) =
                        (&item_t3_tid, &item_lineage_canon)
                    {
                        let auth_id = if lineage.t3_is_migrated_origin.contains(t3_tid) {
                            resolved_canon.as_str()
                        } else {
                            lineage
                                .preferred_native_id_for_harness(resolved_canon, &item.harness_id)
                                .unwrap_or(resolved_canon.as_str())
                        };
                        if item.native_session_id != auth_id {
                            continue;
                        }
                    }
                }

                // Unify `claude-code` <-> `claude-desktop`, `antigravity-acp` <-> `antigravity`,
                // AND T3 Code lineage peers onto any already-bound canonical session!
                let linked_existing_canon: Option<String> = if matches!(
                    item.harness_id.as_str(),
                    "claude-desktop" | "claude-desktop-3p-code"
                ) {
                    self.lookup_bound_canonical_session_id("claude-code", &item.native_session_id)
                        .ok()
                        .flatten()
                } else if item.harness_id == "antigravity-acp" {
                    self.lookup_bound_canonical_session_id("antigravity", &item.native_session_id)
                        .ok()
                        .flatten()
                } else if item.harness_id == "antigravity" {
                    self.lookup_bound_canonical_session_id(
                        "antigravity-acp",
                        &item.native_session_id,
                    )
                    .ok()
                    .flatten()
                } else if item.harness_id == "claude-code" {
                    self.lookup_bound_canonical_session_id(
                        "claude-desktop",
                        &item.native_session_id,
                    )
                    .ok()
                    .flatten()
                    .or_else(|| {
                        self.lookup_bound_canonical_session_id(
                            "claude-desktop-3p-code",
                            &item.native_session_id,
                        )
                        .ok()
                        .flatten()
                    })
                    .or_else(|| {
                        if mesh_has_t3 {
                            item_t3_tid.as_deref().and_then(|t3_tid| {
                                self.lookup_bound_canonical_session_id("t3code", t3_tid)
                                    .ok()
                                    .flatten()
                            })
                        } else {
                            None
                        }
                    })
                } else if item.harness_id == "t3code" {
                    lineage
                        .t3_to_providers
                        .get(&item.native_session_id)
                        .and_then(|peers| {
                            peers.iter().find_map(|(ph, pnid)| {
                                self.lookup_bound_canonical_session_id(ph, pnid)
                                    .ok()
                                    .flatten()
                            })
                        })
                } else if mesh_has_t3 {
                    item_t3_tid.as_deref().and_then(|t3_tid| {
                        self.lookup_bound_canonical_session_id("t3code", t3_tid)
                            .ok()
                            .flatten()
                    })
                } else {
                    None
                }
                .or_else(|| {
                    item_lineage_canon.as_ref().and_then(|rc| {
                        if self.session_metadata(rc).ok().flatten().is_some() {
                            Some(rc.clone())
                        } else {
                            None
                        }
                    })
                });

                if let Some(existing_canon) = linked_existing_canon {
                    let loc_str = if item.harness_id == "t3code" {
                        format!(
                            "{}#thread={}",
                            item.native_locator.display(),
                            item.native_session_id
                        )
                    } else {
                        item.native_locator.to_string_lossy().into_owned()
                    };
                    if self
                        .get_binding(&existing_canon, &item.harness_id)?
                        .is_none()
                    {
                        let bind_mode = if item.harness_id == "antigravity-acp" {
                            "read_only_source"
                        } else {
                            "cow_mirror"
                        };
                        let _ = self.bind_harness_session(
                            &existing_canon,
                            &item.harness_id,
                            &item.native_session_id,
                            &loc_str,
                            bind_mode,
                            now_ms,
                        );
                        let _ = self.ingest_jsonl_delta(
                            &existing_canon,
                            &item.harness_id,
                            &item.native_session_id,
                            &item.native_locator,
                            None,
                            now_ms,
                            probe,
                        );
                        if let Some(t3_title) = item_t3_tid
                            .as_deref()
                            .and_then(|t3| lineage.t3_titles.get(t3))
                            .map(String::as_str)
                            .or_else(|| lineage.title_for_canon(&existing_canon))
                        {
                            let _ = self.update_session_title(&existing_canon, t3_title, now_ms);
                        }
                        if let Some(b) = self.get_binding(&existing_canon, &item.harness_id)? {
                            crate::watcher::prime_binding_cursor_pub(self, &b, now_ms);
                        }
                    }
                    let _ = self.ensure_mesh_project_and_missing_siblings(
                        &mesh,
                        &home_root,
                        &existing_canon,
                        &item.harness_id,
                        &lineage,
                        true,
                        now_ms,
                        probe,
                        &mut report,
                    );
                    continue;
                }

                // Live-from-recent cutoff: skip dormant ancient unbound sessions older than
                // `mesh.min_mtime_ms` (if the user ever resumes an older session later, its
                // mtime/updated_at jumps to `now_ms >= min_mtime_ms` and it auto-syncs live!).
                if mesh.min_mtime_ms > 0 {
                    let item_mtime = discovered_item_mtime_ms(&item, &t3_updated_ms);
                    if item_mtime > 0 && item_mtime < mesh.min_mtime_ms {
                        continue;
                    }
                }

                // Resolve canonical session ID: prefer T3 takeover origin / unified peer UUID so
                // continuing an existing session updates it IN-PLACE with zero duplicates!
                let canon_sid = item_lineage_canon.unwrap_or_else(|| {
                    if is_valid_uuid(&item.native_session_id) {
                        item.native_session_id.clone()
                    } else {
                        let seed = format!("{}:{}", item.harness_id, item.native_session_id);
                        deterministic_uuid_v4(&seed)
                    }
                });

                let ingest_res = self.ingest_jsonl_delta(
                    &canon_sid,
                    &item.harness_id,
                    &item.native_session_id,
                    &item.native_locator,
                    None,
                    now_ms,
                    probe,
                );
                let Ok(ing) = ingest_res else {
                    continue;
                };
                if ing.events_appended == 0 && self.session_head_sequence(&canon_sid)? == 0 {
                    continue;
                }
                if let Some(t3_title) = item_t3_tid
                    .as_deref()
                    .and_then(|t3| lineage.t3_titles.get(t3))
                    .map(String::as_str)
                    .or_else(|| lineage.title_for_canon(&canon_sid))
                {
                    let _ = self.update_session_title(&canon_sid, t3_title, now_ms);
                }
                report.new_sessions_discovered += 1;

                // Pre-bind any linked T3 ↔ provider counterpart discovered in the SAME mesh pass
                // (ONLY when `mesh_has_t3` is explicitly configured!).
                if mesh_has_t3 {
                    if item.harness_id == "t3code" {
                        if let Some(peers) = lineage.t3_to_providers.get(&item.native_session_id) {
                            for (ph, pnid) in peers {
                                if let Some(ploc) = by_key.get(&(ph.clone(), pnid.clone())) {
                                    let bind_mode = if ph == "antigravity-acp" {
                                        "read_only_source"
                                    } else {
                                        "cow_mirror"
                                    };
                                    let _ = self.bind_harness_session(
                                        &canon_sid,
                                        ph,
                                        pnid,
                                        &ploc.to_string_lossy(),
                                        bind_mode,
                                        now_ms,
                                    );
                                    let _ = self.ingest_jsonl_delta(
                                        &canon_sid, ph, pnid, ploc, None, now_ms, probe,
                                    );
                                    if let Some(pb) = self.get_binding(&canon_sid, ph)? {
                                        crate::watcher::prime_binding_cursor_pub(self, &pb, now_ms);
                                    }
                                }
                            }
                        }
                    } else if let Some(ref t3_tid) = item_t3_tid {
                        if t3_db_path.is_file() {
                            let t3_loc = format!("{}#thread={t3_tid}", t3_db_path.display());
                            let _ = self.bind_harness_session(
                                &canon_sid,
                                "t3code",
                                t3_tid,
                                &t3_loc,
                                "cow_mirror",
                                now_ms,
                            );
                            let _ = self.ingest_jsonl_delta(
                                &canon_sid,
                                "t3code",
                                t3_tid,
                                &t3_db_path,
                                None,
                                now_ms,
                                probe,
                            );
                            if let Some(tb) = self.get_binding(&canon_sid, "t3code")? {
                                crate::watcher::prime_binding_cursor_pub(self, &tb, now_ms);
                            }
                        }
                    }
                }

                let _ = self.ensure_mesh_project_and_missing_siblings(
                    &mesh,
                    &home_root,
                    &canon_sid,
                    &item.harness_id,
                    &lineage,
                    false,
                    now_ms,
                    probe,
                    &mut report,
                );
                // Also prime watcher cursor for the originating discovered binding!
                if let Some(orig_b) = self.get_binding(&canon_sid, &item.harness_id)? {
                    crate::watcher::prime_binding_cursor_pub(self, &orig_b, now_ms);
                }
            }
            // Re-run section/project binding after newly discovered sessions are registered
            self.sync_live_projects_and_sections_for_home(&home_root, now_ms);
        }

        Ok(report)
    }

    /// Synchronize native Projects and Section Groups live across Codex (`state_5.sqlite`),
    /// Antigravity (`config/projects/*.json` + `conversation_summaries.db`), and T3 Code
    /// (`statev2.sqlite`, strictly read-only) into canonical `projects`, `section_groups`, and
    /// `section_memberships` tables.
    pub fn sync_live_projects_and_sections_for_home(&mut self, home_root: &Path, now_ms: i64) {
        let reg_project = |store: &mut EventStore, root_raw: &str, name_raw: &str| {
            let canon = crate::adapters::canonicalize_workspace_cwd(root_raw);
            if canon.is_empty()
                || canon == "."
                || canon == "/"
                || is_ephemeral_workspace_for_home(&canon, home_root)
            {
                return;
            }
            let existing: Option<String> = store
                .conn
                .query_row(
                    "SELECT project_id FROM projects WHERE canonical_root_path = ?1 LIMIT 1",
                    [&canon],
                    |r| r.get(0),
                )
                .optional()
                .ok()
                .flatten();
            let pid =
                existing.unwrap_or_else(|| uuid5_namespace_url(&format!("nms-project:{canon}")));
            let title = if name_raw.trim().is_empty() {
                Path::new(&canon)
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("Workspace")
                    .to_string()
            } else {
                name_raw.trim().to_string()
            };
            let _ = store.upsert_project(&pid, &canon, &title, None, now_ms);
        };

        // 1. Codex `state_5.sqlite`: `projects` + `project_roots` + `thread_sections` + memberships
        let codex_state5 = home_root.join(".codex").join("state_5.sqlite");
        if codex_state5.is_file() {
            if let Ok(ro) = Connection::open_with_flags(
                &codex_state5,
                OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
            ) {
                let _ = ro.busy_timeout(std::time::Duration::from_millis(400));
                if let Ok(mut stmt) = ro.prepare(
                    "SELECT p.name, r.path FROM projects p JOIN project_roots r ON r.project_id = p.id",
                ) {
                    if let Ok(rows) =
                        stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
                    {
                        for (pname, ppath) in rows.flatten() {
                            reg_project(self, &ppath, &pname);
                        }
                    }
                }
                let mut sec_names: std::collections::HashMap<String, String> =
                    std::collections::HashMap::new();
                if let Ok(mut stmt) = ro.prepare("SELECT id, name FROM thread_sections") {
                    if let Ok(rows) =
                        stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
                    {
                        for (sid, sname) in rows.flatten() {
                            if !sid.trim().is_empty() && !sname.trim().is_empty() {
                                let _ = self.conn.execute(
                                    "INSERT INTO section_groups(section_id, name, source_origin, updated_at_ms)
                                     VALUES (?1, ?2, 'codex', ?3)
                                     ON CONFLICT(section_id) DO UPDATE SET name = excluded.name, updated_at_ms = MAX(section_groups.updated_at_ms, excluded.updated_at_ms)",
                                    params![&sid, &sname, now_ms],
                                );
                                sec_names.insert(sid, sname);
                            }
                        }
                    }
                }
                if !sec_names.is_empty() {
                    if let Ok(mut stmt) = ro.prepare(
                        "SELECT id, thread_section_id FROM threads WHERE thread_section_id IS NOT NULL AND thread_section_id != ''",
                    ) {
                        if let Ok(rows) = stmt
                            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
                        {
                            for (tid, sec_id) in rows.flatten() {
                                if let Some(sec_name) = sec_names.get(&sec_id) {
                                    if let Ok(canon_sid) =
                                        self.resolve_canonical_session_id("codex", &tid)
                                    {
                                        let _ = self.upsert_section_membership(
                                            &sec_id,
                                            sec_name,
                                            "codex",
                                            &canon_sid,
                                            Some(&tid),
                                            now_ms,
                                        );
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }

        // 2. Antigravity `~/.gemini/config/projects/*.json` + `conversation_summaries.db` `group_id`
        let ag_projects_dir = home_root.join(".gemini").join("config").join("projects");
        if ag_projects_dir.is_dir() {
            if let Ok(rd) = fs::read_dir(&ag_projects_dir) {
                for entry in rd.flatten() {
                    let p = entry.path();
                    if p.extension().and_then(|e| e.to_str()) != Some("json") {
                        continue;
                    }
                    if let Ok(raw) = fs::read_to_string(&p) {
                        if let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw) {
                            let pname = val.get("name").and_then(|v| v.as_str()).unwrap_or("");
                            if let Some(arr) = val
                                .pointer("/projectResources/resources")
                                .and_then(|v| v.as_array())
                            {
                                for r in arr {
                                    if let Some(uri) = r.get("folderUri").and_then(|v| v.as_str()) {
                                        if let Some(decoded) =
                                            crate::antigravity_native::decode_antigravity_file_uri(
                                                uri,
                                            )
                                        {
                                            reg_project(self, &decoded, pname);
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        // 2b. Authoritative Antigravity `config/config.json::conversationGroups.groups`
        //     Read this FIRST so `group_id -> human_name` is known before scanning
        //     `conversation_summaries.db` and `annotations/*.pbtxt` (prevents `ER-009` UUID pollution!).
        let gemini_home = home_root.join(".gemini");
        let ag_config_groups =
            crate::antigravity_native::read_antigravity_conversation_groups(&gemini_home);
        let mut ag_group_names: std::collections::HashMap<String, String> =
            std::collections::HashMap::new();
        for (gid, (gname, conv_ids)) in &ag_config_groups {
            if !gname.trim().is_empty() && !crate::adapters::is_valid_uuid(gname.trim()) {
                ag_group_names.insert(gid.clone(), gname.clone());
                let existing_by_name: Option<String> = self
                    .conn
                    .query_row(
                        "SELECT section_id FROM section_groups WHERE lower(name) = lower(?1) LIMIT 1",
                        [gname],
                        |r| r.get(0),
                    )
                    .optional()
                    .ok()
                    .flatten();
                let eff_sec_id = existing_by_name.unwrap_or_else(|| gid.clone());
                for cid in conv_ids {
                    let canon_opt = self
                        .resolve_canonical_session_id("antigravity", cid)
                        .ok()
                        .or_else(|| {
                            self.resolve_canonical_session_id("antigravity-acp", cid)
                                .ok()
                        });
                    if let Some(canon_sid) = canon_opt {
                        let _ = self.upsert_section_membership(
                            &eff_sec_id,
                            gname,
                            "antigravity",
                            &canon_sid,
                            Some(cid),
                            now_ms,
                        );
                    }
                }
            }
        }

        let ag_sum_db = gemini_home
            .join("antigravity")
            .join("conversation_summaries.db");
        if ag_sum_db.is_file() {
            if let Ok(ro) = Connection::open_with_flags(
                &ag_sum_db,
                OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
            ) {
                let _ = ro.busy_timeout(std::time::Duration::from_millis(400));
                if let Ok(mut stmt) = ro.prepare(
                    "SELECT conversation_id, group_id FROM conversation_summaries WHERE COALESCE(group_id, '') != ''",
                ) {
                    if let Ok(rows) =
                        stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
                    {
                        for (cid, gid) in rows.flatten() {
                            let resolved_name = ag_group_names.get(&gid).cloned().or_else(|| {
                                self.conn
                                    .query_row(
                                        "SELECT name FROM section_groups WHERE section_id = ?1 LIMIT 1",
                                        [&gid],
                                        |r| r.get::<_, String>(0),
                                    )
                                    .optional()
                                    .ok()
                                    .flatten()
                                    .filter(|n| !n.trim().is_empty() && !crate::adapters::is_valid_uuid(n.trim()))
                            });
                            let Some(human_name) = resolved_name.or_else(|| {
                                (!crate::adapters::is_valid_uuid(gid.trim())).then_some(gid.clone())
                            }) else {
                                // Never promote a bare UUID `group_id` into a section name (`ER-009`)
                                continue;
                            };
                            if let Ok(canon_sid) =
                                self.resolve_canonical_session_id("antigravity", &cid)
                            {
                                let _ = self.upsert_section_membership(
                                    &gid,
                                    &human_name,
                                    "antigravity",
                                    &canon_sid,
                                    Some(&cid),
                                    now_ms,
                                );
                            }
                        }
                    }
                }
            }
        }

        // 2c. Antigravity `annotations/*.pbtxt` (`tags:"section:<Name>"` & `conversation_group_id`)
        let ag_ann_dir = gemini_home.join("antigravity").join("annotations");
        if ag_ann_dir.is_dir() {
            if let Ok(entries) = fs::read_dir(&ag_ann_dir) {
                for ent in entries.flatten() {
                    let p = ent.path();
                    if p.extension().and_then(|e| e.to_str()) != Some("pbtxt") {
                        continue;
                    }
                    let Some(cid) = p.file_stem().and_then(|s| s.to_str()) else {
                        continue;
                    };
                    let Some(ann) =
                        crate::antigravity_native::parse_antigravity_annotation_pbtxt(&p)
                    else {
                        continue;
                    };
                    let sec_tag_name = ann
                        .tags
                        .iter()
                        .find_map(|t| t.strip_prefix("section:"))
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty() && !crate::adapters::is_valid_uuid(s));
                    let group_ref = ann
                        .conversation_group_id
                        .filter(|s| !s.trim().is_empty())
                        .or_else(|| ann.group_id.filter(|s| !s.trim().is_empty()));
                    if sec_tag_name.is_none() && group_ref.is_none() {
                        continue;
                    }
                    let canon_opt = self
                        .resolve_canonical_session_id("antigravity", cid)
                        .ok()
                        .or_else(|| {
                            self.resolve_canonical_session_id("antigravity-acp", cid)
                                .ok()
                        });
                    if let Some(canon_sid) = canon_opt {
                        let resolved_from_group = group_ref.as_deref().and_then(|gid| {
                            ag_group_names.get(gid).cloned().or_else(|| {
                                self.conn
                                    .query_row(
                                        "SELECT name FROM section_groups WHERE section_id = ?1 LIMIT 1",
                                        [gid],
                                        |r| r.get::<_, String>(0),
                                    )
                                    .optional()
                                    .ok()
                                    .flatten()
                                    .filter(|n| !n.trim().is_empty() && !crate::adapters::is_valid_uuid(n.trim()))
                            })
                        });
                        let Some(sec_name) =
                            sec_tag_name.clone().or(resolved_from_group).or_else(|| {
                                group_ref
                                    .as_deref()
                                    .filter(|g| !crate::adapters::is_valid_uuid(g.trim()))
                                    .map(ToString::to_string)
                            })
                        else {
                            continue;
                        };
                        // Reuse existing canonical `section_id` when a section with the same name
                        // already exists (e.g. "Destruction Era" across Codex and Antigravity)!
                        let existing_by_name: Option<String> = self
                            .conn
                            .query_row(
                                "SELECT section_id FROM section_groups WHERE lower(name) = lower(?1) LIMIT 1",
                                [&sec_name],
                                |r| r.get(0),
                            )
                            .optional()
                            .ok()
                            .flatten();
                        let sec_id = existing_by_name.or(group_ref).unwrap_or_else(|| {
                            uuid5_namespace_url(&format!("ag-section:{sec_name}"))
                        });
                        let _ = self.upsert_section_membership(
                            &sec_id,
                            &sec_name,
                            "antigravity",
                            &canon_sid,
                            Some(cid),
                            now_ms,
                        );
                    }
                }
            }
        }

        // 3. T3 Code `statev2.sqlite` (`projection_projects`, strictly READ-ONLY!)
        let t3_db = home_root
            .join(".t3")
            .join("userdata")
            .join("statev2.sqlite");
        if t3_db.is_file() {
            if let Ok(ro) = Connection::open_with_flags(
                &t3_db,
                OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
            ) {
                let _ = ro.busy_timeout(std::time::Duration::from_millis(400));
                if let Ok(mut stmt) = ro.prepare(
                    "SELECT title, workspace_root FROM projection_projects WHERE COALESCE(workspace_root, '') != ''",
                ) {
                    if let Ok(rows) =
                        stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
                    {
                        for (title, ws) in rows.flatten() {
                            reg_project(self, &ws, &title);
                        }
                    }
                }
            }
        }

        // 4. Backfill missing/default `project_id` on any canonical session whose `workspace_cwd`
        //    matches a registered project root!
        let missing_proj_sessions: Vec<(String, String)> = self
            .conn
            .prepare(
                "SELECT session_id, workspace_cwd FROM sessions
                 WHERE COALESCE(workspace_cwd, '') != ''
                   AND (project_id IS NULL OR project_id = '' OR project_id = 'default')",
            )
            .ok()
            .and_then(|mut s| {
                s.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
                    .ok()
                    .map(|rows| rows.filter_map(Result::ok).collect())
            })
            .unwrap_or_default();
        for (sid, raw_ws) in missing_proj_sessions {
            let canon = crate::adapters::canonicalize_workspace_cwd(&raw_ws);
            if canon.is_empty() || canon == "." || canon == "/" {
                continue;
            }
            if let Ok(Some(pid)) = self
                .conn
                .query_row(
                    "SELECT project_id FROM projects WHERE canonical_root_path = ?1 AND project_id != 'default' LIMIT 1",
                    [&canon],
                    |r| r.get::<_, String>(0),
                )
                .optional()
            {
                let _ = self.assign_session_project(&sid, &pid, Some(&canon), now_ms);
            }
        }

        // 4b. Prune any stale orphan `section_memberships` whose `section_id` was merged or removed
        let _ = self.conn.execute(
            "DELETE FROM section_memberships WHERE section_id NOT IN (SELECT section_id FROM section_groups)",
            [],
        );

        // 5. Propagate canonical section memberships bidirectionally into Antigravity
        //    (`conversation_summaries.group_id` + `annotations/<cid>.pbtxt`) and Codex
        //    (`state_5.sqlite` `thread_sections` + `threads.thread_section_id`) for bound sessions!
        let sec_links: Vec<(String, String, String)> = self
            .conn
            .prepare(
                "SELECT m.session_id, g.section_id, g.name
                 FROM section_memberships m
                 JOIN section_groups g ON g.section_id = m.section_id",
            )
            .ok()
            .and_then(|mut s| {
                s.query_map([], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                    ))
                })
                .ok()
                .map(|rows| rows.filter_map(Result::ok).collect())
            })
            .unwrap_or_default();
        if !sec_links.is_empty() {
            use crate::runtime_guards::{GuiProcessProbe, OsGuiProcessProbe};
            let gui_probe = OsGuiProcessProbe;
            let ag_root = gemini_home.join("antigravity");
            let ag_sum_db = ag_root.join("conversation_summaries.db");
            let cx_home = home_root.join(".codex");
            let cx_state5 = cx_home.join("state_5.sqlite");
            let ag_gui_busy = ag_sum_db.is_file()
                && gui_probe.is_gui_running_for_target("antigravity", &ag_sum_db);
            let cx_gui_busy =
                cx_state5.is_file() && gui_probe.is_gui_running_for_target("codex", &cx_state5);

            for (canon_sid, sec_id, sec_name) in sec_links {
                if sec_name.trim().is_empty() || crate::adapters::is_valid_uuid(sec_name.trim()) {
                    continue;
                }
                let ag_native_id = self
                    .get_binding(&canon_sid, "antigravity")
                    .ok()
                    .flatten()
                    .map(|b| b.native_session_id)
                    .unwrap_or_else(|| canon_sid.clone());
                if ag_sum_db.is_file() && !ag_gui_busy {
                    if let Ok(rw) = Connection::open_with_flags(
                        &ag_sum_db,
                        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
                    ) {
                        let _ = rw.busy_timeout(std::time::Duration::from_millis(300));
                        let row_exists = rw
                            .query_row(
                                "SELECT 1 FROM conversation_summaries WHERE conversation_id = ?1",
                                [&ag_native_id],
                                |_| Ok(true),
                            )
                            .optional()
                            .ok()
                            .flatten()
                            .unwrap_or(false);
                        if row_exists {
                            // P1-6: resolve/upsert `config.json` FIRST so the exact native group UUID
                            // (`eff_gid`) is written across config.json, conversation_summaries.db, and pbtxt!
                            match crate::antigravity_native::upsert_antigravity_conversation_group_member(
                                &gemini_home,
                                &sec_id,
                                &sec_name,
                                &ag_native_id,
                            ) {
                                Ok(resolved_opt) => {
                                    let eff_gid = resolved_opt.unwrap_or_else(|| sec_id.clone());
                                    if let Err(err) = rw.execute(
                                        "UPDATE conversation_summaries SET group_id = ?1
                                         WHERE conversation_id = ?2 AND COALESCE(group_id, '') != ?1",
                                        params![&eff_gid, &ag_native_id],
                                    ) {
                                        eprintln!(
                                            "[nms] warning: failed updating Antigravity conversation_summaries.group_id for {ag_native_id}: {err}"
                                        );
                                    }
                                    let ann_path = ag_root
                                        .join("annotations")
                                        .join(format!("{ag_native_id}.pbtxt"));
                                    let needs_ann_update = !ann_path.is_file()
                                        || crate::antigravity_native::parse_antigravity_annotation_pbtxt(
                                            &ann_path,
                                        )
                                        .map(|a| {
                                            a.conversation_group_id.as_deref() != Some(eff_gid.as_str())
                                                || !a.tags.iter().any(|t| t == &format!("section:{sec_name}"))
                                        })
                                        .unwrap_or(true);
                                    if needs_ann_update {
                                        let title = self
                                            .session_title(&canon_sid)
                                            .ok()
                                            .flatten()
                                            .or_else(|| {
                                                rw.query_row(
                                                    "SELECT title FROM conversation_summaries WHERE conversation_id = ?1",
                                                    [&ag_native_id],
                                                    |r| r.get::<_, String>(0),
                                                )
                                                .ok()
                                            })
                                            .unwrap_or_else(|| ag_native_id.clone());
                                        if let Err(err) =
                                            crate::antigravity_native::write_antigravity_annotation_with_meta(
                                                &ag_root,
                                                &ag_native_id,
                                                &title,
                                                None,
                                                Some(&eff_gid),
                                                Some(&sec_name),
                                                now_ms,
                                            )
                                        {
                                            eprintln!(
                                                "[nms] warning: failed updating Antigravity annotation for {ag_native_id}: {err}"
                                            );
                                        }
                                    }
                                }
                                Err(err) => {
                                    eprintln!(
                                        "[nms] warning: failed updating Antigravity config.json group for {ag_native_id}: {err}"
                                    );
                                }
                            }
                        }
                    }
                }
                let cx_native_id = self
                    .get_binding(&canon_sid, "codex")
                    .ok()
                    .flatten()
                    .map(|b| b.native_session_id)
                    .unwrap_or_else(|| canon_sid.clone());
                if cx_state5.is_file() && !cx_gui_busy {
                    if let Err(err) = crate::adapters::upsert_codex_state_5_section_membership(
                        &cx_state5,
                        &cx_home,
                        &cx_native_id,
                        &sec_id,
                        &sec_name,
                        now_ms,
                    ) {
                        eprintln!(
                            "[nms] warning: failed syncing Codex section membership for {cx_native_id}: {err}"
                        );
                    }
                }
            }
        }
    }

    /// One-time safe upgrade (v3) for pre-v1.6 canonical sessions, multi-provider sessions whose
    /// `antigravity-acp` segment lacked full tool/thinking steps (e.g. `01a0b8fc` / `eee14a11.db`),
    /// mid-stream truncated Markdown fragments, and canonical `tool_call`/`tool_result` pairing gaps!
    pub fn backfill_rich_fidelity_epoch_v2(
        &mut self,
        home_root: &Path,
        now_ms: i64,
        probe: &dyn ProcessLivenessProbe,
    ) -> Result<usize, StoreError> {
        const EPOCH_KEY: &str = "rich_fidelity_epoch_v3_done";
        if self.get_coordinator_meta_text(EPOCH_KEY)?.as_deref() == Some("1") {
            return Ok(0);
        }
        let session_ids: Vec<String> = {
            let mut stmt = self
                .conn
                .prepare("SELECT session_id FROM sessions ORDER BY updated_at_ms DESC")?;
            let rows = stmt
                .query_map([], |r| r.get::<_, String>(0))?
                .filter_map(Result::ok)
                .collect();
            rows
        };

        let mut upgraded = 0usize;
        let mut had_rebuild_failure = false;
        for sid in session_ids {
            let events = match self.list_session(&sid) {
                Ok(e) => e,
                Err(_) => continue,
            };

            // Measure canonical pairing health (`missing_res` / `orphan_res`)!
            let mut tc_ids: std::collections::HashSet<String> = std::collections::HashSet::new();
            let mut tr_ids: std::collections::HashSet<String> = std::collections::HashSet::new();
            for e in &events {
                if e.event_type != "message.appended" {
                    continue;
                }
                let role = e.payload.get("role").and_then(|v| v.as_str()).unwrap_or("");
                let cid = e
                    .payload
                    .get("call_id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                if !cid.is_empty() {
                    if role == "tool_call" {
                        tc_ids.insert(cid.to_string());
                    } else if role == "tool_result" {
                        tr_ids.insert(cid.to_string());
                    }
                }
            }
            let missing_res_cnt = tc_ids.difference(&tr_ids).count();
            let orphan_res_cnt = tr_ids.difference(&tc_ids).count();
            let has_pairing_gap = missing_res_cnt > 0 || orphan_res_cnt > 0;

            let mut rebuilt_source_harness: Option<String> = None;

            // Prefer `antigravity-acp` `.db`, then standalone `antigravity` `.db`
            let source_binding = self
                .get_binding(&sid, "antigravity-acp")
                .ok()
                .flatten()
                .or_else(|| self.get_binding(&sid, "antigravity").ok().flatten())
                .filter(|b| {
                    let p = Path::new(&b.native_locator);
                    p.is_file() && p.extension().and_then(|e| e.to_str()) == Some("db")
                });
            if let Some(src_b) = source_binding {
                let src_path = PathBuf::from(&src_b.native_locator);
                let src_h = src_b.harness_id.as_str();
                // Count canonical events belonging SPECIFICALLY to `src_h` vs OTHER harnesses!
                let other_events: Vec<crate::SessionEvent> = events
                    .iter()
                    .filter(|e| {
                        let sh = e
                            .payload
                            .get("source_harness")
                            .and_then(|v| v.as_str())
                            .unwrap_or("");
                        !sh.is_empty() && sh != src_h
                    })
                    .cloned()
                    .collect();
                let is_multi_provider = !other_events.is_empty();
                let canon_src_rich_cnt = events
                    .iter()
                    .filter(|e| {
                        let sh = e
                            .payload
                            .get("source_harness")
                            .and_then(|v| v.as_str())
                            .unwrap_or(src_h);
                        sh == src_h
                            && e.event_type == "message.appended"
                            && matches!(
                                e.payload.get("role").and_then(|v| v.as_str()),
                                Some("tool_call" | "tool_result" | "thinking")
                            )
                    })
                    .count();
                let canon_src_asst_chars: usize = events
                    .iter()
                    .filter(|e| {
                        let sh = e
                            .payload
                            .get("source_harness")
                            .and_then(|v| v.as_str())
                            .unwrap_or(src_h);
                        sh == src_h
                            && e.event_type == "message.appended"
                            && e.payload.get("role").and_then(|v| v.as_str()) == Some("assistant")
                    })
                    .map(|e| {
                        e.payload
                            .get("text")
                            .and_then(|v| v.as_str())
                            .map(str::len)
                            .unwrap_or(0)
                    })
                    .sum();
                let canon_src_msg_cnt = events
                    .iter()
                    .filter(|e| {
                        let sh = e
                            .payload
                            .get("source_harness")
                            .and_then(|v| v.as_str())
                            .unwrap_or(src_h);
                        sh == src_h
                            && e.event_type == "message.appended"
                            && matches!(
                                e.payload.get("role").and_then(|v| v.as_str()),
                                Some("user" | "assistant")
                            )
                    })
                    .count();

                // Guard against blindly scanning a 461 MB preserved target DB when no ACP source exists
                let preserve_key = format!("preserve:ag:{}", src_path.display());
                let is_preserved_target_db = src_h == "antigravity"
                    && self
                        .get_coordinator_meta_text(&preserve_key)
                        .ok()
                        .flatten()
                        .map(|s| s != "none" && !s.is_empty())
                        .unwrap_or(false);

                if !is_preserved_target_db {
                    if let Ok((decoded, _)) =
                        crate::antigravity_native::read_antigravity_conv_db_steps(
                            &src_path, -1, now_ms,
                        )
                    {
                        let rich_cnt = decoded
                            .iter()
                            .filter(|s| {
                                matches!(
                                    s.kind,
                                    crate::antigravity_native::AntigravityDecodedStepKind::Thinking
                                        | crate::antigravity_native::AntigravityDecodedStepKind::ToolCall
                                        | crate::antigravity_native::AntigravityDecodedStepKind::ToolResult
                                )
                            })
                            .count();
                        let src_msg_cnt = decoded
                            .iter()
                            .filter(|s| {
                                matches!(
                                    s.kind,
                                    crate::antigravity_native::AntigravityDecodedStepKind::UserInput
                                        | crate::antigravity_native::AntigravityDecodedStepKind::Assistant
                                )
                            })
                            .count();
                        let src_asst_chars: usize = decoded
                            .iter()
                            .filter(|s| {
                                matches!(
                                    s.kind,
                                    crate::antigravity_native::AntigravityDecodedStepKind::Assistant
                                )
                            })
                            .map(|s| s.text.len())
                            .sum();
                        let needs_rich_upgrade = rich_cnt > canon_src_rich_cnt + 20;
                        let needs_truncation_heal = src_asst_chars > canon_src_asst_chars + 200
                            && src_asst_chars * 10 > canon_src_asst_chars * 12;
                        let needs_rebuild =
                            needs_rich_upgrade || needs_truncation_heal || has_pairing_gap;

                        if needs_rebuild
                            && (canon_src_msg_cnt == 0 || src_msg_cnt + 2 >= canon_src_msg_cnt)
                        {
                            let prev_meta = self.session_metadata(&sid).ok().flatten();
                            let session_bindings_for_inc: Vec<(String, String)> = self
                                .list_bindings()
                                .unwrap_or_default()
                                .into_iter()
                                .filter(|b| b.session_id == sid)
                                .map(|b| (b.native_session_id, b.native_locator))
                                .collect();
                            let rebuild_res: Result<(), StoreError> = (|| {
                                let tx = self.conn.transaction_with_behavior(
                                    rusqlite::TransactionBehavior::Immediate,
                                )?;
                                tx.execute(
                                    "DELETE FROM session_events WHERE session_id = ?1",
                                    [&sid],
                                )?;
                                let _ = tx.execute(
                                    "DELETE FROM session_events_fts WHERE session_id = ?1",
                                    [&sid],
                                );
                                // If multi-provider (e.g. `01a0b8fc` with 6,839 Codex events + ACP DB),
                                // replay all non-ACP events first while repairing any orphan tool_result!
                                // CRITICAL: propagate EVERY `append_in_tx` error (`?`) so ANY failure
                                // rolls back the transaction cleanly and never commits partial history!
                                if is_multi_provider {
                                    let mut replayed_tc: std::collections::HashSet<String> =
                                        std::collections::HashSet::new();
                                    let mut replayed_tr: std::collections::HashSet<String> =
                                        std::collections::HashSet::new();
                                    for ev in &other_events {
                                        if ev.event_type == "message.appended"
                                            && ev.payload.get("role").and_then(|v| v.as_str())
                                                == Some("tool_result")
                                        {
                                            if let Some(cid) =
                                                ev.payload.get("call_id").and_then(|v| v.as_str())
                                            {
                                                if !cid.is_empty() && !replayed_tc.contains(cid) {
                                                    replayed_tc.insert(cid.to_string());
                                                    let mut cp = std::collections::BTreeMap::new();
                                                    cp.insert(
                                                        "role".into(),
                                                        serde_json::Value::String(
                                                            "tool_call".into(),
                                                        ),
                                                    );
                                                    cp.insert(
                                                        "call_id".into(),
                                                        serde_json::Value::String(cid.to_string()),
                                                    );
                                                    cp.insert(
                                                        "tool_name".into(),
                                                        serde_json::Value::String(
                                                            ev.payload
                                                                .get("tool_name")
                                                                .and_then(|v| v.as_str())
                                                                .unwrap_or("tool")
                                                                .to_string(),
                                                        ),
                                                    );
                                                    cp.insert(
                                                        "arguments_json".into(),
                                                        serde_json::Value::String("{}".into()),
                                                    );
                                                    cp.insert(
                                                        "text".into(),
                                                        serde_json::Value::String(
                                                            "tool:tool".into(),
                                                        ),
                                                    );
                                                    if let Some(sh) =
                                                        ev.payload.get("source_harness")
                                                    {
                                                        cp.insert(
                                                            "source_harness".into(),
                                                            sh.clone(),
                                                        );
                                                    }
                                                    Self::append_in_tx(
                                                        &tx,
                                                        crate::EventDraft {
                                                            event_id: format!(
                                                                "repair-tc-{sid}-{cid}"
                                                            ),
                                                            session_id: sid.clone(),
                                                            actor_id: ev.actor_id.clone(),
                                                            fencing_token: ev.fencing_token.clone(),
                                                            event_type: "message.appended".into(),
                                                            recorded_at: ev.recorded_at.clone(),
                                                            payload: cp,
                                                        },
                                                    )?;
                                                }
                                                replayed_tr.insert(cid.to_string());
                                            }
                                        } else if ev.event_type == "message.appended"
                                            && ev.payload.get("role").and_then(|v| v.as_str())
                                                == Some("tool_call")
                                        {
                                            if let Some(cid) =
                                                ev.payload.get("call_id").and_then(|v| v.as_str())
                                            {
                                                if !cid.is_empty() {
                                                    replayed_tc.insert(cid.to_string());
                                                }
                                            }
                                        }
                                        Self::append_in_tx(
                                            &tx,
                                            crate::EventDraft {
                                                event_id: ev.event_id.clone(),
                                                session_id: sid.clone(),
                                                actor_id: ev.actor_id.clone(),
                                                fencing_token: ev.fencing_token.clone(),
                                                event_type: ev.event_type.clone(),
                                                recorded_at: ev.recorded_at.clone(),
                                                payload: ev.payload.clone(),
                                            },
                                        )?;
                                    }
                                    // P1-5a: derive monotonic fencing_token from replayed `other_events`
                                    // instead of hardcoding `"1"` (prevents FencedOut loops whenever
                                    // `other_events` already advanced fencing_token > 1)!
                                    let max_replayed_tok: u64 = other_events
                                        .iter()
                                        .filter_map(|e| e.fencing_token.parse::<u64>().ok())
                                        .max()
                                        .unwrap_or(1);
                                    let repair_fencing_tok = max_replayed_tok.to_string();
                                    // Pair any remaining unmatched tool_call in other_events
                                    for missing_cid in replayed_tc.difference(&replayed_tr) {
                                        let mut rp = std::collections::BTreeMap::new();
                                        rp.insert(
                                            "role".into(),
                                            serde_json::Value::String("tool_result".into()),
                                        );
                                        rp.insert(
                                            "call_id".into(),
                                            serde_json::Value::String(missing_cid.clone()),
                                        );
                                        rp.insert(
                                            "text".into(),
                                            serde_json::Value::String(
                                                "[Tool call terminated without recorded output]"
                                                    .into(),
                                            ),
                                        );
                                        rp.insert("is_error".into(), serde_json::Value::Bool(true));
                                        rp.insert(
                                            "source_harness".into(),
                                            serde_json::Value::String("codex".into()),
                                        );
                                        Self::append_in_tx(
                                            &tx,
                                            crate::EventDraft {
                                                event_id: format!("repair-tr-{sid}-{missing_cid}"),
                                                session_id: sid.clone(),
                                                actor_id: "ingest:codex".into(),
                                                fencing_token: repair_fencing_tok.clone(),
                                                event_type: "message.appended".into(),
                                                recorded_at: crate::time_util::epoch_ms_to_rfc3339(
                                                    now_ms,
                                                )
                                                .unwrap_or_else(|_| {
                                                    crate::time_util::now_rfc3339_utc()
                                                }),
                                                payload: rp,
                                            },
                                        )?;
                                    }
                                }
                                tx.execute(
                                    "UPDATE harness_session_bindings
                                     SET ingest_byte_offset = 0
                                     WHERE session_id = ?1 AND harness_id = ?2",
                                    params![&sid, &src_b.harness_id],
                                )?;
                                // Invalidate ONLY this session's incremental projection cursors!
                                for (nid, loc) in &session_bindings_for_inc {
                                    let raw_loc = loc.split('#').next().unwrap_or(loc);
                                    tx.execute(
                                        "DELETE FROM coordinator_meta
                                         WHERE meta_key IN (?1, ?2, ?3)",
                                        params![
                                            format!("inc:codex:{nid}"),
                                            format!("inc:ag:{nid}"),
                                            format!("inc:cc:{raw_loc}"),
                                        ],
                                    )?;
                                }
                                tx.commit()?;
                                Ok(())
                            })(
                            );
                            let cleared = match rebuild_res {
                                Ok(()) => true,
                                Err(_) => {
                                    had_rebuild_failure = true;
                                    false
                                }
                            };
                            if cleared {
                                match self.ingest_antigravity_conv_db(
                                    &sid,
                                    &src_b.harness_id,
                                    &src_b.native_session_id,
                                    &src_path,
                                    None,
                                    now_ms,
                                    probe,
                                ) {
                                    Ok(_) => {
                                        if let Some(pm) = prev_meta {
                                            if let Some(pid) =
                                                pm.project_id.filter(|s| !s.is_empty())
                                            {
                                                let _ = self.assign_session_project(
                                                    &sid,
                                                    &pid,
                                                    pm.workspace_cwd.as_deref(),
                                                    now_ms,
                                                );
                                            }
                                            if !pm.title.trim().is_empty() {
                                                let _ = self.conn.execute(
                                                    "UPDATE sessions SET title = ?1 WHERE session_id = ?2",
                                                    params![&pm.title, &sid],
                                                );
                                            }
                                        }
                                        rebuilt_source_harness = Some(src_b.harness_id);
                                    }
                                    Err(_) => {
                                        // P1-5b: NEVER leave canonical session emptied when ingest fails!
                                        // Atomically restore the pre-rebuild `events` snapshot and mark
                                        // `had_rebuild_failure = true` so `EPOCH_KEY` is NOT marked done.
                                        had_rebuild_failure = true;
                                        if let Ok(restore_tx) = self.conn.transaction_with_behavior(
                                            rusqlite::TransactionBehavior::Immediate,
                                        ) {
                                            let _ = restore_tx.execute(
                                                "DELETE FROM session_events WHERE session_id = ?1",
                                                [&sid],
                                            );
                                            let _ = restore_tx.execute(
                                                "DELETE FROM session_events_fts WHERE session_id = ?1",
                                                [&sid],
                                            );
                                            let mut restored_ok = true;
                                            for orig_ev in &events {
                                                if Self::append_in_tx(
                                                    &restore_tx,
                                                    crate::EventDraft {
                                                        event_id: orig_ev.event_id.clone(),
                                                        session_id: sid.clone(),
                                                        actor_id: orig_ev.actor_id.clone(),
                                                        fencing_token: orig_ev
                                                            .fencing_token
                                                            .clone(),
                                                        event_type: orig_ev.event_type.clone(),
                                                        recorded_at: orig_ev.recorded_at.clone(),
                                                        payload: orig_ev.payload.clone(),
                                                    },
                                                )
                                                .is_err()
                                                {
                                                    restored_ok = false;
                                                    break;
                                                }
                                            }
                                            if restored_ok {
                                                let _ = restore_tx.execute(
                                                    "UPDATE harness_session_bindings
                                                     SET ingest_byte_offset = ?1
                                                     WHERE session_id = ?2 AND harness_id = ?3",
                                                    params![
                                                        src_b.ingest_byte_offset as i64,
                                                        &sid,
                                                        &src_b.harness_id
                                                    ],
                                                );
                                                let _ = restore_tx.commit();
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }

            if rebuilt_source_harness.is_none() {
                continue;
            }

            // Re-project writable sibling mirrors with full rich fidelity (`step_type=132`,
            // Codex `thread_items`, Claude chronological `thinking`/`tool_use`/`tool_result`)!
            let siblings: Vec<_> = self
                .list_bindings()
                .unwrap_or_default()
                .into_iter()
                .filter(|b| b.session_id == sid)
                .collect();
            let ws_cwd = self
                .session_metadata(&sid)
                .ok()
                .flatten()
                .and_then(|m| m.workspace_cwd)
                .unwrap_or_default();
            for sib in siblings {
                if rebuilt_source_harness.as_deref() == Some(sib.harness_id.as_str())
                    || sib.sync_mode == "read_only_source"
                    || sib.harness_id == "antigravity-acp"
                {
                    continue;
                }
                let raw_loc = sib
                    .native_locator
                    .split('#')
                    .next()
                    .unwrap_or(&sib.native_locator);
                let sib_path = PathBuf::from(raw_loc);
                let extra_home = if matches!(
                    sib.harness_id.as_str(),
                    "claude-desktop" | "claude-desktop-3p-code"
                ) {
                    Some(home_root.to_path_buf())
                } else {
                    infer_extra_home_from_locator(&sib.harness_id, &sib.native_locator)
                };
                let _ = self.project_harness_session_guarded(
                    &sid,
                    &sib.harness_id,
                    &sib.native_session_id,
                    &sib_path,
                    extra_home.as_deref(),
                    &ws_cwd,
                    now_ms,
                    &crate::runtime_guards::OsGuiProcessProbe,
                );
                if let Ok(Some(fresh)) = self.get_binding(&sid, &sib.harness_id) {
                    crate::watcher::prime_binding_cursor_pub(self, &fresh, now_ms);
                }
            }
            self.shrink_memory();
            upgraded += 1;
        }
        if !had_rebuild_failure {
            let _ = self.set_coordinator_meta_text(EPOCH_KEY, "1");
        }
        self.shrink_memory();
        Ok(upgraded)
    }

    /// One-time canonical tool-call/result identity hygiene across ALL sessions:
    /// guarantees ZERO duplicate `call_id`s, ZERO orphan `tool_result`s, and ZERO historical
    /// unmatched `tool_call`s across the entire canonical database, then refreshes affected mirrors.
    pub fn repair_canonical_tool_pairing_epoch_v1(
        &mut self,
        home_root: &Path,
        now_ms: i64,
    ) -> Result<usize, StoreError> {
        const EPOCH_KEY: &str = "canonical_pairing_epoch_v1_done";
        if self.get_coordinator_meta_text(EPOCH_KEY)?.as_deref() == Some("1") {
            return Ok(0);
        }
        let session_ids: Vec<String> = {
            let mut stmt = self
                .conn
                .prepare("SELECT session_id FROM sessions ORDER BY updated_at_ms DESC")?;
            let rows = stmt
                .query_map([], |r| r.get::<_, String>(0))?
                .filter_map(Result::ok)
                .collect();
            rows
        };

        let mut repaired = 0usize;
        for sid in session_ids {
            let events = match self.list_session_unchecked_fast(&sid) {
                Ok(e) => e,
                Err(_) => continue,
            };
            let mut tc_counts: std::collections::HashMap<String, usize> =
                std::collections::HashMap::new();
            let mut tr_counts: std::collections::HashMap<String, usize> =
                std::collections::HashMap::new();
            for ev in &events {
                if ev.event_type != "message.appended" {
                    continue;
                }
                let role = ev
                    .payload
                    .get("role")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let cid = ev
                    .payload
                    .get("call_id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                if cid.is_empty() {
                    continue;
                }
                if role == "tool_call" {
                    *tc_counts.entry(cid.to_string()).or_default() += 1;
                } else if role == "tool_result" {
                    *tr_counts.entry(cid.to_string()).or_default() += 1;
                }
            }
            let has_dup_tc = tc_counts.values().any(|&c| c > 1);
            let has_dup_tr = tr_counts.values().any(|&c| c > 1);
            let has_missing = tc_counts.keys().any(|k| !tr_counts.contains_key(k));
            let has_orphan = tr_counts.keys().any(|k| !tc_counts.contains_key(k));
            if !has_dup_tc && !has_dup_tr && !has_missing && !has_orphan {
                continue;
            }

            let prev_meta = self.session_metadata(&sid).ok().flatten();
            let mut seen_tc: std::collections::HashSet<String> = std::collections::HashSet::new();
            let mut seen_tr: std::collections::HashSet<String> = std::collections::HashSet::new();
            let mut pending_tc_meta: Vec<(String, String, String, String)> = Vec::new();
            let mut clean_drafts: Vec<crate::EventDraft> = Vec::with_capacity(events.len());
            for ev in &events {
                if ev.event_type == "message.appended" {
                    let role = ev
                        .payload
                        .get("role")
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    let cid = ev
                        .payload
                        .get("call_id")
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    if !cid.is_empty() && role == "tool_call" {
                        if !seen_tc.insert(cid.to_string()) {
                            continue;
                        }
                        let tname = ev
                            .payload
                            .get("tool_name")
                            .and_then(|v| v.as_str())
                            .unwrap_or("tool")
                            .to_string();
                        let sh = ev
                            .payload
                            .get("source_harness")
                            .and_then(|v| v.as_str())
                            .unwrap_or("unknown")
                            .to_string();
                        pending_tc_meta.push((cid.to_string(), tname, sh, ev.recorded_at.clone()));
                    } else if !cid.is_empty() && role == "tool_result" {
                        if !seen_tr.insert(cid.to_string()) {
                            continue;
                        }
                        if seen_tc.insert(cid.to_string()) {
                            let mut cp = std::collections::BTreeMap::new();
                            cp.insert("role".into(), serde_json::Value::String("tool_call".into()));
                            cp.insert("call_id".into(), serde_json::Value::String(cid.to_string()));
                            let tname = ev
                                .payload
                                .get("tool_name")
                                .and_then(|v| v.as_str())
                                .unwrap_or("tool");
                            cp.insert(
                                "tool_name".into(),
                                serde_json::Value::String(tname.to_string()),
                            );
                            cp.insert(
                                "arguments_json".into(),
                                serde_json::Value::String("{}".into()),
                            );
                            cp.insert(
                                "text".into(),
                                serde_json::Value::String(format!("tool:{tname}")),
                            );
                            if let Some(sh) = ev.payload.get("source_harness") {
                                cp.insert("source_harness".into(), sh.clone());
                            }
                            clean_drafts.push(crate::EventDraft {
                                event_id: format!("pair-tc-{sid}-{cid}"),
                                session_id: sid.clone(),
                                actor_id: ev.actor_id.clone(),
                                fencing_token: ev.fencing_token.clone(),
                                event_type: "message.appended".into(),
                                recorded_at: ev.recorded_at.clone(),
                                payload: cp,
                            });
                        }
                    }
                }
                clean_drafts.push(crate::EventDraft {
                    event_id: ev.event_id.clone(),
                    session_id: sid.clone(),
                    actor_id: ev.actor_id.clone(),
                    fencing_token: ev.fencing_token.clone(),
                    event_type: ev.event_type.clone(),
                    recorded_at: ev.recorded_at.clone(),
                    payload: ev.payload.clone(),
                });
            }
            let last_tok = events
                .last()
                .map(|e| e.fencing_token.clone())
                .unwrap_or_else(|| "1".into());
            for (cid, tname, sh, ts) in pending_tc_meta {
                if !seen_tr.contains(&cid) {
                    let mut rp = std::collections::BTreeMap::new();
                    rp.insert(
                        "role".into(),
                        serde_json::Value::String("tool_result".into()),
                    );
                    rp.insert("call_id".into(), serde_json::Value::String(cid.clone()));
                    rp.insert("tool_name".into(), serde_json::Value::String(tname));
                    rp.insert(
                        "text".into(),
                        serde_json::Value::String(
                            "[Tool call terminated without recorded output]".into(),
                        ),
                    );
                    rp.insert("is_error".into(), serde_json::Value::Bool(true));
                    rp.insert("source_harness".into(), serde_json::Value::String(sh));
                    clean_drafts.push(crate::EventDraft {
                        event_id: format!("pair-tr-{sid}-{cid}"),
                        session_id: sid.clone(),
                        actor_id: "ingest:pairing-hygiene".into(),
                        fencing_token: last_tok.clone(),
                        event_type: "message.appended".into(),
                        recorded_at: ts,
                        payload: rp,
                    });
                }
            }

            let session_bindings_for_inc: Vec<(String, String)> = self
                .list_bindings()
                .unwrap_or_default()
                .into_iter()
                .filter(|b| b.session_id == sid)
                .map(|b| (b.native_session_id, b.native_locator))
                .collect();
            let committed = {
                let tx = self
                    .conn
                    .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
                tx.execute("DELETE FROM session_events WHERE session_id = ?1", [&sid])?;
                let _ = tx.execute(
                    "DELETE FROM session_events_fts WHERE session_id = ?1",
                    [&sid],
                );
                for d in clean_drafts {
                    let _ = Self::append_in_tx(&tx, d)?;
                }
                for (nid, loc) in &session_bindings_for_inc {
                    let raw_loc = loc.split('#').next().unwrap_or(loc);
                    tx.execute(
                        "DELETE FROM coordinator_meta WHERE meta_key IN (?1, ?2, ?3)",
                        params![
                            format!("inc:codex:{nid}"),
                            format!("inc:ag:{nid}"),
                            format!("inc:cc:{raw_loc}"),
                        ],
                    )?;
                }
                tx.commit().is_ok()
            };
            if committed {
                if let Some(pm) = prev_meta {
                    if let Some(pid) = pm.project_id.filter(|s| !s.is_empty()) {
                        let _ = self.assign_session_project(
                            &sid,
                            &pid,
                            pm.workspace_cwd.as_deref(),
                            now_ms,
                        );
                    }
                    if !pm.title.trim().is_empty() {
                        let _ = self.conn.execute(
                            "UPDATE sessions SET title = ?1 WHERE session_id = ?2",
                            params![&pm.title, &sid],
                        );
                    }
                }
                let siblings: Vec<_> = self
                    .list_bindings()
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|b| b.session_id == sid)
                    .collect();
                let ws_cwd = self
                    .session_metadata(&sid)
                    .ok()
                    .flatten()
                    .and_then(|m| m.workspace_cwd)
                    .unwrap_or_default();
                for sib in siblings {
                    if sib.sync_mode == "read_only_source" || sib.harness_id == "antigravity-acp" {
                        continue;
                    }
                    let raw_loc = sib
                        .native_locator
                        .split('#')
                        .next()
                        .unwrap_or(&sib.native_locator);
                    let sib_path = PathBuf::from(raw_loc);
                    let extra_home = if matches!(
                        sib.harness_id.as_str(),
                        "claude-desktop" | "claude-desktop-3p-code"
                    ) {
                        Some(home_root.to_path_buf())
                    } else {
                        infer_extra_home_from_locator(&sib.harness_id, &sib.native_locator)
                    };
                    let _ = self.project_harness_session_guarded(
                        &sid,
                        &sib.harness_id,
                        &sib.native_session_id,
                        &sib_path,
                        extra_home.as_deref(),
                        &ws_cwd,
                        now_ms,
                        &crate::runtime_guards::OsGuiProcessProbe,
                    );
                    if let Ok(Some(fresh)) = self.get_binding(&sid, &sib.harness_id) {
                        crate::watcher::prime_binding_cursor_pub(self, &fresh, now_ms);
                    }
                }
                self.shrink_memory();
                repaired += 1;
            }
        }
        let _ = self.set_coordinator_meta_text(EPOCH_KEY, "1");
        self.shrink_memory();
        Ok(repaired)
    }
}

fn path_mtime_ms(p: &Path) -> i64 {
    fs::metadata(p)
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_millis().min(i64::MAX as u128) as i64)
        .unwrap_or(0)
}

fn load_t3_thread_updated_ms(db_path: &Path) -> std::collections::HashMap<String, i64> {
    let mut map = std::collections::HashMap::new();
    if !db_path.is_file() {
        return map;
    }
    let Ok(ro) = Connection::open_with_flags(
        db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    ) else {
        return map;
    };
    let Ok(mut stmt) = ro.prepare(
        "SELECT thread_id, updated_at FROM orchestration_v2_projection_threads WHERE deleted_at IS NULL",
    ) else {
        return map;
    };
    let Ok(rows) = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
    else {
        return map;
    };
    for (tid, upd) in rows.flatten() {
        if let Ok(ms) = crate::time_util::rfc3339_to_epoch_ms(&upd) {
            map.insert(tid, ms);
        }
    }
    map
}

fn discovered_item_mtime_ms(
    item: &DiscoveredNativeSession,
    t3_updated_ms: &std::collections::HashMap<String, i64>,
) -> i64 {
    match item.harness_id.as_str() {
        "antigravity" | "antigravity-acp" => {
            if item.native_locator.extension().and_then(|e| e.to_str()) == Some("db") {
                let db_m = path_mtime_ms(&item.native_locator);
                let wal_name = format!(
                    "{}-wal",
                    item.native_locator
                        .file_name()
                        .map(|s| s.to_string_lossy().into_owned())
                        .unwrap_or_default()
                );
                let wal_m = path_mtime_ms(&item.native_locator.with_file_name(wal_name));
                db_m.max(wal_m)
            } else {
                let (_, tfile) =
                    crate::adapters_tier1::resolve_antigravity_paths(&item.native_locator);
                let tf = path_mtime_ms(&tfile);
                if tf > 0 {
                    tf
                } else {
                    path_mtime_ms(&item.native_locator)
                }
            }
        }
        "t3code" | "t3-code" => t3_updated_ms
            .get(&item.native_session_id)
            .copied()
            .unwrap_or_else(|| path_mtime_ms(&item.native_locator)),
        _ => path_mtime_ms(&item.native_locator),
    }
}
