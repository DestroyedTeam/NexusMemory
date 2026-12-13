//! Unified Cross-Harness Resource Plane Live Sync (`skills_registry`, `mcp_registry`, `plugins_registry`).
//!
//! Enforces mandatory safety invariants:
//! 1. **Zero Credential Leakage**: Every MCP env var / HTTP header matching secret key rules OR
//!    secret token markers (`sk-ant-...`, `sk-proj-...`, `ghp_...`, `AKIA...`, `AIza...`, `Bearer ...`,
//!    JWT, Slack, Stripe, NPM, PEM private keys) is deterministically stripped to `${ENV_VAR}` BEFORE
//!    entering SQLite `mcp_registry` or any projected target config!
//! 2. **Strict Path Containment & Symlink Rejection**: Rejects NUL bytes, `..` traversal, and symlinks
//!    inside skill trees so untrusted skill bundles can never escape authorized roots.
//! 3. **Antigravity-Safe CoW / Physical Copy Deployment**: Deploys skills using macOS APFS `clonefile`
//!    Copy-on-Write (with atomic `0600` regular-file copy fallback) — never symlinks!
//! 4. **Format-Preserving Surgical MCP Patching**: Preserves all unrelated settings in JSON configs
//!    (`mcpServers` / OpenCode `mcp` / Zed `context_servers`), Codex `config.toml` (`[mcp_servers.<name>]`),
//!    and Goose `config.yaml` (`extensions:`), recording `sync_echo_guards` digests.
//! 5. **3-Tier Plugin Governance**: Classifies `P1_declarative`, `P2_hook` (always `enabled = false`
//!    until explicit approval!), and `P3_native_ext` runtime manifests.

use crate::adapters::{atomic_write_private, sha256_hex};
use crate::store::{EventStore, StoreError};
use rusqlite::{params, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Component, Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillFileEntry {
    pub rel_path: String,
    pub sha256: String,
    pub size_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillRegistryEntry {
    pub skill_name: String,
    pub scope: String,
    pub project_id: String,
    pub source_harness: String,
    pub canonical_dir: String,
    pub description: String,
    pub manifest_sha256: String,
    pub files: Vec<SkillFileEntry>,
    pub frontmatter: BTreeMap<String, String>,
    pub updated_at_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpRegistryEntry {
    pub server_name: String,
    pub scope: String,
    pub project_id: String,
    pub source_harness: String,
    pub transport: String,
    pub command: Option<String>,
    pub args: Vec<String>,
    pub url: Option<String>,
    pub env_template: BTreeMap<String, String>,
    pub headers_template: BTreeMap<String, String>,
    pub stripped_secret_keys: Vec<String>,
    pub updated_at_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginRegistryEntry {
    pub plugin_id: String,
    pub name: String,
    pub tier: String, // P1_declarative | P2_hook | P3_native_ext
    pub runtime_family: String,
    pub source_harness: String,
    pub scope: String,
    pub enabled: bool,
    pub approved_at_ms: Option<i64>,
    pub metadata: BTreeMap<String, Value>,
    pub updated_at_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResourceScanReport {
    pub skills_registered: usize,
    pub mcp_servers_registered: usize,
    pub plugins_registered: usize,
    #[serde(default)]
    pub rules_registered: usize,
    pub redacted_secret_counts: BTreeMap<String, usize>,
    pub skipped_items: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuleRegistryEntry {
    pub rule_key: String,
    pub scope: String,
    pub project_id: String,
    pub source_harness: String,
    pub content_md: String,
    pub content_sha256: String,
    pub updated_at_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuleSyncReport {
    pub target_harness: String,
    pub rule_path: String,
    pub content_sha256: String,
    pub changed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillSyncReport {
    pub target_harness: String,
    pub target_skills_root: String,
    pub deployed_skills: Vec<String>,
    pub deploy_mode: String,
    pub copied_files: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpSyncReport {
    pub target_harness: String,
    pub config_path: String,
    pub format: String,
    pub servers_written: usize,
    pub preserved_unrelated_keys: usize,
    pub content_sha256: String,
}

pub fn harness_skill_rel_paths(harness: &str) -> Option<(&'static str, &'static str)> {
    match harness {
        "claude-code" | "claude-desktop-3p" | "claude-desktop-3p-code" => {
            Some((".claude/skills", ".claude/skills"))
        }
        "codex" | "codex-cli" | "codex-app" => Some((".codex/skills", ".codex/skills")),
        "antigravity" | "universal" => Some((".agents/skills", ".agents/skills")),
        "cursor" => Some((".cursor/skills", ".cursor/skills")),
        "windsurf" => Some((".windsurf/skills", ".windsurf/skills")),
        "opencode" => Some((".config/opencode/skills", ".opencode/skills")),
        "cline" => Some((".cline/skills", ".cline/skills")),
        "roo" => Some((".roo/skills", ".roo/skills")),
        "dsh" => Some((".dsh/skills", ".dsh/skills")),
        "gemini-cli" | "gemini" => Some((".gemini/skills", ".gemini/skills")),
        "pi" => Some((".pi/agent/skills", ".pi/skills")),
        "goose" => Some((".config/goose/skills", ".goose/skills")),
        "kiro" => Some((".kiro/skills", ".kiro/skills")),
        "zed" => Some((".config/zed/skills", ".zed/skills")),
        "workbuddy" => Some((".workbuddy/skills", ".workbuddy/skills")),
        "t3code" | "t3-code" => Some((".agents/skills", ".agents/skills")),
        _ => None,
    }
}

/// Return the canonical relative MCP configuration path (`(user_rel, project_rel)`) for a Harness.
pub fn harness_mcp_config_rel_paths(harness: &str) -> Option<(&'static str, &'static str)> {
    match harness {
        "claude-code" | "claude-desktop-3p-code" => Some((".claude/settings.json", ".mcp.json")),
        "codex" | "codex-cli" | "codex-app" => Some((".codex/config.toml", ".codex/config.toml")),
        "antigravity" => Some((
            ".gemini/antigravity/mcp_config.json",
            ".gemini/mcp_config.json",
        )),
        "cursor" => Some((".cursor/mcp.json", ".cursor/mcp.json")),
        "windsurf" => Some((".codeium/windsurf/mcp_config.json", ".windsurf/mcp.json")),
        "opencode" => Some((".config/opencode/opencode.json", "opencode.json")),
        "gemini-cli" | "gemini" => Some((".gemini/settings.json", ".gemini/settings.json")),
        "pi" => Some((".pi/agent/mcp.json", ".pi/mcp.json")),
        "kiro" => Some((".kiro/settings/mcp.json", ".kiro/settings/mcp.json")),
        "zed" => Some((".config/zed/settings.json", ".zed/settings.json")),
        "goose" => Some((".config/goose/config.yaml", ".goose/config.yaml")),
        "cline" | "cline-roo" => Some((".cline/cline_mcp_settings.json", ".cline/mcp.json")),
        "workbuddy" => Some((".workbuddy/mcp.json", ".workbuddy/mcp.json")),
        "t3code" | "t3-code" => Some((".t3/settings.json", ".t3/settings.json")),
        _ => None,
    }
}

/// Return the canonical relative Rules/Instructions file path (`(user_rel, project_rel)`) for a Harness.
pub fn harness_rules_rel_paths(harness: &str) -> Option<(&'static str, &'static str)> {
    match harness {
        "claude-code" | "claude-desktop-3p-code" => Some((".claude/CLAUDE.md", "CLAUDE.md")),
        "codex" | "codex-cli" | "codex-app" => Some((".codex/AGENTS.md", "AGENTS.md")),
        "antigravity" => Some((
            ".gemini/antigravity/RULES.md",
            ".agents/rules/nexus-rules.md",
        )),
        "gemini-cli" | "gemini" => Some((".gemini/GEMINI.md", "GEMINI.md")),
        "opencode" => Some((".config/opencode/AGENTS.md", ".opencode/AGENTS.md")),
        "pi" => Some((".pi/agent/AGENTS.md", ".pi/AGENTS.md")),
        "workbuddy" => Some((".workbuddy/AGENTS.md", ".workbuddy/AGENTS.md")),
        "t3code" | "t3-code" => Some((".t3/AGENTS.md", ".t3/AGENTS.md")),
        "cursor" => Some((".cursor/rules/nexus-rules.md", ".cursorrules")),
        "windsurf" => Some((".windsurf/rules/nexus-rules.md", ".windsurfrules")),
        "cline" | "cline-roo" => Some((".cline/rules/nexus-rules.md", ".clinerules")),
        "goose" => Some((".config/goose/.goosehints", ".goosehints")),
        _ => None,
    }
}

/// Discover existing T3-embedded Antigravity ACP profile directories under
/// `<home>/.t3/userdata/providers/antigravity/<profile_hash>` (sorted deterministically).
/// Pure read-only discovery (`P0-3`): NEVER gated by write fences so read-only `antigravity-acp`
/// session discovery/watching/scanning continues working on live `$HOME`. Write/delete callers
/// MUST explicitly guard with `is_live_t3_userdata_resource_write_allowed(...)`.
pub fn t3_embedded_antigravity_profile_dirs(home_root: &Path) -> Vec<PathBuf> {
    let base = home_root
        .join(".t3")
        .join("userdata")
        .join("providers")
        .join("antigravity");
    let Ok(rd) = fs::read_dir(&base) else {
        return Vec::new();
    };
    let mut out: Vec<PathBuf> = rd
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir() && (p.join("config").is_dir() || p.join("antigravity-acp").is_dir()))
        .collect();
    out.sort();
    out
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResourceWatchRoot {
    pub watch_id: String,
    pub scope: String, // user | project
    pub project_id: String,
    pub base_root: String,
    pub canonical_skills_root: String,
    pub harnesses: Vec<String>,
    pub auto_sync_skills: bool,
    pub auto_sync_mcp: bool,
    #[serde(default = "default_rules_true")]
    pub auto_sync_rules: bool,
    pub updated_at_ms: i64,
}

fn default_rules_true() -> bool {
    true
}

/// Sanitize a single directory / skill segment, rejecting traversal or control characters.
pub fn sanitize_single_segment(name: &str, fallback: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| {
            if matches!(
                c,
                '/' | '\\' | '\0' | ':' | '*' | '?' | '"' | '<' | '>' | '|' | '\r' | '\n' | '\t'
            ) || c.is_control()
            {
                '_'
            } else {
                c
            }
        })
        .collect();
    let trimmed = cleaned.trim_matches(|c| c == '.' || c == ' ');
    if trimmed.is_empty() || trimmed == "." || trimmed == ".." || trimmed.contains("..") {
        fallback.to_string()
    } else {
        trimmed.chars().take(128).collect()
    }
}

/// Verify `rel_path` is a clean relative path without `..`, root components, or NUL bytes,
/// and that `root.join(rel_path)` stays strictly within `root` without traversing symlinks!
pub fn verify_safe_relative_subpath(root: &Path, rel_path: &Path) -> Result<PathBuf, StoreError> {
    let raw_str = rel_path.to_string_lossy();
    if raw_str.is_empty() || raw_str.contains('\0') {
        return Err(StoreError::Conflict(format!(
            "unsafe empty or NUL path: {raw_str}"
        )));
    }
    for comp in rel_path.components() {
        match comp {
            Component::Normal(_) => {}
            _ => {
                return Err(StoreError::Conflict(format!(
                    "path traversal rejected in relative path: {}",
                    rel_path.display()
                )));
            }
        }
    }
    let canon_root = fs::canonicalize(root)?;
    let joined = canon_root.join(rel_path);

    // Verify no intermediate or leaf symlink exists along `rel_path`
    let mut probe = canon_root.clone();
    for comp in rel_path.components() {
        probe.push(comp);
        if let Ok(meta) = fs::symlink_metadata(&probe) {
            if meta.file_type().is_symlink() {
                return Err(StoreError::Conflict(format!(
                    "symlink rejected inside contained root: {}",
                    probe.display()
                )));
            }
        }
    }

    if joined.exists() {
        let canon_target = fs::canonicalize(&joined)?;
        if !canon_target.starts_with(&canon_root) || canon_target == canon_root {
            return Err(StoreError::Conflict(format!(
                "path escapes authorized root {}: {}",
                canon_root.display(),
                canon_target.display()
            )));
        }
    }
    Ok(joined)
}

// ── Deterministic Pure-Rust Secret Scanner & Redactor ────────────────────────

pub fn is_secret_env_key(key: &str) -> bool {
    if key.is_empty() {
        return false;
    }
    let norm = key.replace('-', "_").to_ascii_lowercase();
    let parts: Vec<&str> = norm.split('_').filter(|s| !s.is_empty()).collect();
    for (idx, part) in parts.iter().enumerate() {
        if matches!(
            *part,
            "key"
                | "apikey"
                | "secret"
                | "token"
                | "pass"
                | "password"
                | "pwd"
                | "auth"
                | "authorization"
                | "cookie"
                | "session"
                | "credential"
                | "pat"
                | "bearer"
                | "dsn"
                | "private"
        ) {
            return true;
        }
        if *part == "api" && parts.get(idx + 1) == Some(&"key") {
            return true;
        }
        if matches!(
            *part,
            "database" | "db" | "postgres" | "postgresql" | "mysql" | "mongo" | "mongodb" | "redis"
        ) && matches!(
            parts.get(idx + 1).copied(),
            Some("url" | "uri" | "dsn" | "conn" | "connection")
        ) {
            return true;
        }
    }
    false
}

fn is_token_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'-'
}

fn take_while_ascii<F: Fn(u8) -> bool>(bytes: &[u8], start: usize, pred: F) -> usize {
    let mut i = start;
    while i < bytes.len() && pred(bytes[i]) {
        i += 1;
    }
    i
}

/// Pure-Rust precision token scanner + redactor matching `src/nexus_memory/security.py`.
pub fn redact_text(input: &str) -> (String, BTreeMap<String, usize>) {
    if input.len() < 12 {
        return (input.to_string(), BTreeMap::new());
    }
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut text = input.to_string();

    // 1. Multi-line PEM private key blocks
    while let Some(start) = text.find("-----BEGIN ") {
        let header_end = text[start..].find("PRIVATE KEY-----");
        if let Some(he) = header_end {
            if he <= 48 {
                let replace_end = if let Some(end_marker) = text[start + he..].find("-----END ") {
                    let tail_start = start + he + end_marker;
                    if let Some(close_dashes) = text[tail_start..].find("PRIVATE KEY-----") {
                        tail_start + close_dashes + "PRIVATE KEY-----".len()
                    } else {
                        start + he + "PRIVATE KEY-----".len()
                    }
                } else {
                    start + he + "PRIVATE KEY-----".len()
                };
                text.replace_range(start..replace_end, "[REDACTED:private_key_block]");
                *counts.entry("private_key_block".into()).or_insert(0) += 1;
                continue;
            }
        }
        break;
    }

    // 1b. Embedded URI credentials (`scheme://user:password@host`)
    {
        let mut cursor = 0usize;
        while let Some(rel_sep) = text[cursor..].find("://") {
            let auth_start = cursor + rel_sep + 3;
            let tail = &text[auth_start..];
            let delim_end = tail
                .find(|c: char| {
                    c.is_whitespace() || matches!(c, '/' | '?' | '#' | '"' | '\'' | ')' | ']')
                })
                .unwrap_or(tail.len());
            let authority = &tail[..delim_end];
            if let Some(at_pos) = authority.rfind('@') {
                let userinfo = &authority[..at_pos];
                if let Some(colon_pos) = userinfo.find(':') {
                    let pass_part = &userinfo[colon_pos + 1..];
                    if !pass_part.is_empty()
                        && !pass_part.starts_with("${")
                        && !userinfo.contains("[REDACTED:")
                    {
                        let rep_end = auth_start + at_pos;
                        text.replace_range(auth_start..rep_end, "[REDACTED:uri_credentials]");
                        *counts.entry("uri_credentials".into()).or_insert(0) += 1;
                        cursor = auth_start + "[REDACTED:uri_credentials]".len();
                        continue;
                    }
                }
            }
            cursor = auth_start;
        }
    }

    // 2. Single-pass vendor token redaction
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < bytes.len() {
        let rest = &text[i..];

        // Anthropic: `sk-ant-[A-Za-z0-9_-]{20,}`
        if rest.starts_with("sk-ant-") {
            let end = take_while_ascii(bytes, i + 7, is_token_char);
            if end - (i + 7) >= 20 {
                out.push_str("[REDACTED:anthropic_api_key]");
                *counts.entry("anthropic_api_key".into()).or_insert(0) += 1;
                i = end;
                continue;
            }
        }

        // Stripe: `(sk|rk|pk)_(live|test)_[0-9A-Za-z]{16,}`
        let mut matched_stripe = false;
        for pfx in [
            "sk_live_", "sk_test_", "rk_live_", "rk_test_", "pk_live_", "pk_test_",
        ] {
            if rest.starts_with(pfx) {
                let end = take_while_ascii(bytes, i + pfx.len(), |b| b.is_ascii_alphanumeric());
                if end - (i + pfx.len()) >= 16 {
                    out.push_str("[REDACTED:stripe_key]");
                    *counts.entry("stripe_key".into()).or_insert(0) += 1;
                    i = end;
                    matched_stripe = true;
                    break;
                }
            }
        }
        if matched_stripe {
            continue;
        }

        // OpenAI: `sk-(?!ant-)[A-Za-z0-9_-]{24,}`
        if rest.starts_with("sk-") && !rest.starts_with("sk-ant-") {
            let end = take_while_ascii(bytes, i + 3, is_token_char);
            if end - (i + 3) >= 24 {
                out.push_str("[REDACTED:openai_api_key]");
                *counts.entry("openai_api_key".into()).or_insert(0) += 1;
                i = end;
                continue;
            }
        }

        // GitHub tokens: `gh[pousr]_[A-Za-z0-9_]{20,}` or `github_pat_[A-Za-z0-9_]{22,}`
        if rest.starts_with("github_pat_") {
            let end = take_while_ascii(bytes, i + 11, |b| b.is_ascii_alphanumeric() || b == b'_');
            if end - (i + 11) >= 22 {
                out.push_str("[REDACTED:github_token]");
                *counts.entry("github_token".into()).or_insert(0) += 1;
                i = end;
                continue;
            }
        }
        if matches!(
            rest.get(..4),
            Some("ghp_" | "gho_" | "ghu_" | "ghs_" | "ghr_")
        ) {
            let end = take_while_ascii(bytes, i + 4, |b| b.is_ascii_alphanumeric() || b == b'_');
            if end - (i + 4) >= 20 {
                out.push_str("[REDACTED:github_token]");
                *counts.entry("github_token".into()).or_insert(0) += 1;
                i = end;
                continue;
            }
        }

        // AWS Access Key ID: `(AKIA|ASIA)[A-Z0-9]{16}`
        if rest.starts_with("AKIA") || rest.starts_with("ASIA") {
            let end = take_while_ascii(bytes, i + 4, |b| {
                b.is_ascii_uppercase() || b.is_ascii_digit()
            });
            if end - (i + 4) == 16 {
                out.push_str("[REDACTED:aws_access_key_id]");
                *counts.entry("aws_access_key_id".into()).or_insert(0) += 1;
                i = end;
                continue;
            }
        }

        // Google API Key: `AIza[0-9A-Za-z_-]{35}`
        if rest.starts_with("AIza") {
            let end = take_while_ascii(bytes, i + 4, is_token_char);
            if end - (i + 4) == 35 {
                out.push_str("[REDACTED:google_api_key]");
                *counts.entry("google_api_key".into()).or_insert(0) += 1;
                i = end;
                continue;
            }
        }

        // Slack token: `xox[abposr]-[0-9A-Za-z-]{10,}`
        if matches!(
            rest.get(..5),
            Some("xoxb-" | "xoxa-" | "xoxp-" | "xoxo-" | "xoxs-" | "xoxr-")
        ) {
            let end = take_while_ascii(bytes, i + 5, |b| b.is_ascii_alphanumeric() || b == b'-');
            if end - (i + 5) >= 10 {
                out.push_str("[REDACTED:slack_token]");
                *counts.entry("slack_token".into()).or_insert(0) += 1;
                i = end;
                continue;
            }
        }

        // NPM token: `npm_[A-Za-z0-9]{30,}`
        if rest.starts_with("npm_") {
            let end = take_while_ascii(bytes, i + 4, |b| b.is_ascii_alphanumeric());
            if end - (i + 4) >= 30 {
                out.push_str("[REDACTED:npm_token]");
                *counts.entry("npm_token".into()).or_insert(0) += 1;
                i = end;
                continue;
            }
        }

        // JWT token: `eyJ... .eyJ... . ...`
        if rest.starts_with("eyJ") {
            let p1 = take_while_ascii(bytes, i, is_token_char);
            if p1 - i >= 13 && bytes.get(p1) == Some(&b'.') && text[p1 + 1..].starts_with("eyJ") {
                let p2 = take_while_ascii(bytes, p1 + 1, is_token_char);
                if p2 - (p1 + 1) >= 13 && bytes.get(p2) == Some(&b'.') {
                    let p3 = take_while_ascii(bytes, p2 + 1, is_token_char);
                    if p3 - (p2 + 1) >= 10 {
                        out.push_str("[REDACTED:jwt_token]");
                        *counts.entry("jwt_token".into()).or_insert(0) += 1;
                        i = p3;
                        continue;
                    }
                }
            }
        }

        // Bearer token: `Bearer\s+[A-Za-z0-9._~+/=-]{20,}`
        if rest.starts_with("Bearer ") {
            let ws_end = take_while_ascii(bytes, i + 6, |b| b == b' ' || b == b'\t');
            let tok_end = take_while_ascii(bytes, ws_end, |b| {
                b.is_ascii_alphanumeric()
                    || matches!(b, b'.' | b'_' | b'~' | b'+' | b'/' | b'=' | b'-')
            });
            if tok_end - ws_end >= 20 {
                out.push_str(&text[i..ws_end]);
                out.push_str("[REDACTED:bearer_token]");
                *counts.entry("bearer_token".into()).or_insert(0) += 1;
                i = tok_end;
                continue;
            }
        }

        let ch = rest.chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }

    (out, counts)
}

pub fn scan_secret_markers(text: &str) -> BTreeMap<String, usize> {
    redact_text(text).1
}

fn env_var_placeholder_for_key(key: &str) -> String {
    let upper: String = key
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_uppercase()
            } else {
                '_'
            }
        })
        .collect();
    let trimmed = upper.trim_matches('_');
    let name = if trimmed.is_empty() {
        "SECRET_VALUE"
    } else {
        trimmed
    };
    format!("${{{name}}}")
}

/// Sanitize an MCP `env` or `headers` mapping into safe `${ENV_VAR}` placeholders!
pub fn sanitize_mcp_mapping(
    raw: Option<&Value>,
) -> (
    BTreeMap<String, String>,
    Vec<String>,
    BTreeMap<String, usize>,
) {
    let Some(Value::Object(map)) = raw else {
        return (BTreeMap::new(), Vec::new(), BTreeMap::new());
    };
    let mut safe = BTreeMap::new();
    let mut stripped = Vec::new();
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();

    for (key, raw_val) in map {
        let val_str = match raw_val {
            Value::Null => String::new(),
            Value::String(s) => s.clone(),
            other => other.to_string(),
        };
        let already_placeholder = val_str.starts_with("${") && val_str.ends_with('}');
        let marker_hits = scan_secret_markers(&val_str);
        if is_secret_env_key(key) || !marker_hits.is_empty() {
            let tpl = if already_placeholder {
                val_str.clone()
            } else {
                env_var_placeholder_for_key(key)
            };
            safe.insert(key.clone(), tpl);
            if !already_placeholder && !val_str.is_empty() {
                stripped.push(key.clone());
                *counts.entry("mcp_secret_env".into()).or_insert(0) += 1;
                for (mk, cnt) in marker_hits {
                    *counts.entry(mk).or_insert(0) += cnt;
                }
            }
        } else {
            let (redacted, rcounts) = redact_text(&val_str);
            safe.insert(key.clone(), redacted);
            for (mk, cnt) in rcounts {
                *counts.entry(mk).or_insert(0) += cnt;
            }
        }
    }
    stripped.sort();
    stripped.dedup();
    (safe, stripped, counts)
}

// ── Skill Frontmatter & CoW / Physical Copy Helpers ──────────────────────────

pub fn parse_skill_frontmatter(md_text: &str) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let Some(after_open) = md_text.strip_prefix("---") else {
        return out;
    };
    let Some(end_idx) = after_open.find("\n---") else {
        return out;
    };
    let fm_block = &after_open[..end_idx];
    let mut block_key: Option<String> = None;
    let mut block_lines: Vec<String> = Vec::new();
    let flush_block = |out: &mut BTreeMap<String, String>,
                       block_key: &mut Option<String>,
                       block_lines: &mut Vec<String>| {
        if let Some(k) = block_key.take() {
            let joined = block_lines.join(" ").trim().to_string();
            out.insert(k, joined);
            block_lines.clear();
        }
    };
    for line in fm_block.lines() {
        let is_indented = line.starts_with(' ') || line.starts_with('\t');
        let trimmed = line.trim();
        if block_key.is_some() {
            if is_indented || trimmed.is_empty() {
                if !trimmed.is_empty() {
                    block_lines.push(trimmed.to_string());
                }
                continue;
            }
            flush_block(&mut out, &mut block_key, &mut block_lines);
        }
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            let key = k.trim();
            let raw_val = v.trim();
            if key.is_empty() {
                continue;
            }
            if matches!(raw_val, ">" | "|-" | ">-" | "|") {
                block_key = Some(key.to_string());
                block_lines.clear();
            } else {
                let val = raw_val.trim_matches('"').trim_matches('\'');
                out.insert(key.to_string(), val.to_string());
            }
        }
    }
    flush_block(&mut out, &mut block_key, &mut block_lines);
    out
}

/// Deploy `src_file` -> `dst_file` as an independent `0600` regular file (NEVER a symlink!).
/// Attempts zero-copy APFS `clonefile` on macOS first, falling back seamlessly to atomic `0600` copy.
pub fn deploy_file_cow_or_copy(
    src_file: &Path,
    dst_file: &Path,
) -> Result<&'static str, StoreError> {
    let sym_meta = fs::symlink_metadata(src_file)?;
    if sym_meta.file_type().is_symlink() {
        return Err(StoreError::Conflict(format!(
            "refusing to deploy symlinked skill file: {}",
            src_file.display()
        )));
    }
    if let Some(parent) = dst_file.parent() {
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

    #[cfg(target_os = "macos")]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        let tmp_name = format!(
            ".{}.cow-tmp-{}",
            dst_file
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| "skill".into()),
            std::process::id()
        );
        let tmp_dst = dst_file.with_file_name(tmp_name);
        if tmp_dst.exists() {
            let _ = fs::remove_file(&tmp_dst);
        }
        if let (Ok(c_src), Ok(c_tmp)) = (
            CString::new(src_file.as_os_str().as_bytes()),
            CString::new(tmp_dst.as_os_str().as_bytes()),
        ) {
            // SAFETY: `clonefile` takes two valid NUL-terminated paths and `0` flags.
            let rc = unsafe { libc::clonefile(c_src.as_ptr(), c_tmp.as_ptr(), 0) };
            if rc == 0 {
                if let Ok(meta) = fs::metadata(&tmp_dst) {
                    let mut p = meta.permissions();
                    p.set_mode(0o600);
                    let _ = fs::set_permissions(&tmp_dst, p);
                }
                fs::rename(&tmp_dst, dst_file)?;
                return Ok("apfs_clone_cow");
            }
            let _ = fs::remove_file(&tmp_dst);
        }
    }

    let bytes = fs::read(src_file)?;
    atomic_write_private(dst_file, &bytes)?;
    Ok("atomic_copy")
}

fn collect_skill_files_recursive(
    root: &Path,
    cur: &Path,
    out: &mut Vec<(String, PathBuf)>,
) -> Result<(), StoreError> {
    let mut entries: Vec<PathBuf> = fs::read_dir(cur)?
        .filter_map(|e| e.ok().map(|x| x.path()))
        .collect();
    entries.sort();
    for entry in entries {
        let meta = fs::symlink_metadata(&entry)?;
        if meta.file_type().is_symlink() {
            return Err(StoreError::Conflict(format!(
                "symlink escape rejected inside skill directory: {}",
                entry.display()
            )));
        }
        let rel = entry
            .strip_prefix(root)
            .map_err(|e| StoreError::State(e.to_string()))?;
        let _ = verify_safe_relative_subpath(root, rel)?;
        if meta.is_dir() {
            collect_skill_files_recursive(root, &entry, out)?;
        } else if meta.is_file() {
            let rel_posix = rel
                .components()
                .map(|c| c.as_os_str().to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join("/");
            out.push((rel_posix, entry));
        }
    }
    Ok(())
}

// ── Minimal Deterministic Codex `[mcp_servers.*]` TOML Parser ────────────────

fn parse_toml_string_literal(raw: &str) -> String {
    let t = raw.trim();
    if t.starts_with('"') && t.ends_with('"') && t.len() >= 2 {
        serde_json::from_str::<String>(t).unwrap_or_else(|_| t[1..t.len() - 1].to_string())
    } else if t.starts_with('\'') && t.ends_with('\'') && t.len() >= 2 {
        t[1..t.len() - 1].to_string()
    } else {
        t.to_string()
    }
}

fn strip_toml_line_comment(raw: &str) -> &str {
    let mut in_double = false;
    let mut in_single = false;
    let mut escaped = false;
    for (idx, ch) in raw.char_indices() {
        if in_double {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_double = false;
            }
        } else if in_single {
            if ch == '\'' {
                in_single = false;
            }
        } else {
            match ch {
                '"' => in_double = true,
                '\'' => in_single = true,
                '#' => return &raw[..idx],
                _ => {}
            }
        }
    }
    raw
}

fn split_toml_table_segments(sec: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_double = false;
    let mut in_single = false;
    let mut escaped = false;

    for ch in sec.chars() {
        if in_double {
            cur.push(ch);
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_double = false;
            }
        } else if in_single {
            cur.push(ch);
            if ch == '\'' {
                in_single = false;
            }
        } else {
            match ch {
                '"' => {
                    in_double = true;
                    cur.push(ch);
                }
                '\'' => {
                    in_single = true;
                    cur.push(ch);
                }
                '.' => {
                    let seg = parse_toml_string_literal(cur.trim());
                    if seg.is_empty() {
                        return Vec::new();
                    }
                    out.push(seg);
                    cur.clear();
                }
                _ => cur.push(ch),
            }
        }
    }

    if in_double || in_single {
        return Vec::new();
    }
    let seg = parse_toml_string_literal(cur.trim());
    if seg.is_empty() {
        return Vec::new();
    }
    out.push(seg);
    out
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CodexMcpSubtable {
    Root,
    Env,
    Headers,
}

fn parse_codex_toml_mcp_servers(toml_text: &str) -> BTreeMap<String, Value> {
    let mut servers: BTreeMap<String, Map<String, Value>> = BTreeMap::new();
    let mut active_server: Option<(String, CodexMcpSubtable)> = None;

    for raw_line in toml_text.lines() {
        let line = strip_toml_line_comment(raw_line).trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with("[[") && line.ends_with("]]") {
            active_server = None;
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            let sec = line[1..line.len() - 1].trim();
            let segs = split_toml_table_segments(sec);
            active_server = match segs.as_slice() {
                [root, srv] if root == "mcp_servers" => Some((srv.clone(), CodexMcpSubtable::Root)),
                [root, srv, sub] if root == "mcp_servers" && sub == "env" => {
                    Some((srv.clone(), CodexMcpSubtable::Env))
                }
                [root, srv, sub]
                    if root == "mcp_servers"
                        && matches!(sub.as_str(), "headers" | "http_headers") =>
                {
                    Some((srv.clone(), CodexMcpSubtable::Headers))
                }
                // Generalized nested subtable guard: ANY other nested table such as
                // `[mcp_servers.<name>.env_http_headers]`, `.oauth`, `.tools`, etc. is
                // NEVER registered as a bogus standalone MCP server!
                _ => None,
            };
            continue;
        }
        let Some((ref srv_name, subtable)) = active_server else {
            continue;
        };
        let Some((k_raw, v_raw)) = line.split_once('=') else {
            continue;
        };
        let key = parse_toml_string_literal(k_raw.trim());
        let val_trim = v_raw.trim();
        let entry = servers.entry(srv_name.clone()).or_default();
        match subtable {
            CodexMcpSubtable::Env => {
                let env_obj = entry
                    .entry("env")
                    .or_insert_with(|| Value::Object(Map::new()));
                if let Some(emap) = env_obj.as_object_mut() {
                    emap.insert(key, Value::String(parse_toml_string_literal(val_trim)));
                }
            }
            CodexMcpSubtable::Headers => {
                let hdr_obj = entry
                    .entry("headers")
                    .or_insert_with(|| Value::Object(Map::new()));
                if let Some(hmap) = hdr_obj.as_object_mut() {
                    hmap.insert(key, Value::String(parse_toml_string_literal(val_trim)));
                }
            }
            CodexMcpSubtable::Root => {
                if key == "args" && val_trim.starts_with('[') {
                    if let Ok(arr) = serde_json::from_str::<Vec<String>>(val_trim) {
                        entry.insert(
                            "args".into(),
                            Value::Array(arr.into_iter().map(Value::String).collect()),
                        );
                    }
                } else {
                    entry.insert(key, Value::String(parse_toml_string_literal(val_trim)));
                }
            }
        }
    }

    servers
        .into_iter()
        .filter(|(_, m)| {
            let has_cmd = m
                .get("command")
                .and_then(Value::as_str)
                .map(|s| !s.trim().is_empty())
                .unwrap_or(false);
            let has_url = m
                .get("url")
                .and_then(Value::as_str)
                .map(|s| !s.trim().is_empty())
                .unwrap_or(false);
            has_cmd || has_url
        })
        .map(|(k, v)| (k, Value::Object(v)))
        .collect()
}

/// Minimal deterministic parser for Goose `config.yaml` `extensions:` MCP entries.
fn parse_goose_yaml_mcp_servers(yaml_text: &str) -> BTreeMap<String, Value> {
    let mut servers: BTreeMap<String, Map<String, Value>> = BTreeMap::new();
    let mut in_extensions = false;
    let mut active_ext: Option<String> = None;
    let mut in_envs = false;

    for raw_line in yaml_text.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let indent = raw_line.len() - raw_line.trim_start().len();
        if indent == 0 {
            in_extensions = trimmed == "extensions:";
            active_ext = None;
            in_envs = false;
            continue;
        }
        if !in_extensions {
            continue;
        }
        if indent == 2 && trimmed.ends_with(':') {
            let name = trimmed
                .trim_end_matches(':')
                .trim_matches('"')
                .trim_matches('\'');
            active_ext = Some(name.to_string());
            in_envs = false;
            continue;
        }
        let Some(ref ext_name) = active_ext else {
            continue;
        };
        if indent == 4 && trimmed == "envs:" {
            in_envs = true;
            continue;
        }
        if indent == 4 {
            in_envs = false;
        }
        let Some((k_raw, v_raw)) = trimmed.split_once(':') else {
            continue;
        };
        let key = k_raw.trim().trim_matches('"').trim_matches('\'');
        let val = v_raw.trim();
        let entry = servers.entry(ext_name.clone()).or_default();
        if in_envs && indent >= 6 {
            let env_obj = entry
                .entry("env")
                .or_insert_with(|| Value::Object(Map::new()));
            if let Some(emap) = env_obj.as_object_mut() {
                emap.insert(
                    key.to_string(),
                    Value::String(parse_toml_string_literal(val)),
                );
            }
        } else if indent == 4 {
            match key {
                "cmd" => {
                    entry.insert(
                        "command".into(),
                        Value::String(parse_toml_string_literal(val)),
                    );
                }
                "args" if val.starts_with('[') => {
                    if let Ok(arr) = serde_json::from_str::<Vec<String>>(val) {
                        entry.insert(
                            "args".into(),
                            Value::Array(arr.into_iter().map(Value::String).collect()),
                        );
                    }
                }
                "uri" => {
                    entry.insert("url".into(), Value::String(parse_toml_string_literal(val)));
                }
                "type" => {
                    entry.insert("type".into(), Value::String(parse_toml_string_literal(val)));
                }
                _ => {}
            }
        }
    }

    servers
        .into_iter()
        .filter(|(_, m)| m.contains_key("command") || m.contains_key("url"))
        .map(|(k, v)| (k, Value::Object(v)))
        .collect()
}

fn path_mtime_nanos(path: &Path) -> u128 {
    fs::metadata(path)
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0)
}

fn dir_latest_mtime_nanos(dir: &Path) -> u128 {
    let mut best = path_mtime_nanos(dir);
    let mut stack = vec![dir.to_path_buf()];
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
                let ns = meta
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|d| d.as_nanos())
                    .unwrap_or(0);
                best = best.max(ns);
            }
        }
    }
    best
}

fn replace_managed_block(
    existing: &str,
    begin_marker: &str,
    end_marker: &str,
    new_block: &str,
) -> String {
    if let Some(b_idx) = existing.find(begin_marker) {
        if let Some(e_rel) = existing[b_idx..].find(end_marker) {
            let e_idx = b_idx + e_rel + end_marker.len();
            let mut out = String::with_capacity(existing.len() + new_block.len());
            out.push_str(existing[..b_idx].trim_end());
            if !out.is_empty() {
                out.push_str("\n\n");
            }
            out.push_str(new_block.trim_end());
            let tail = existing[e_idx..].trim_start();
            if !tail.is_empty() {
                out.push_str("\n\n");
                out.push_str(tail);
            }
            out.push('\n');
            return out;
        }
    }
    let trimmed = existing.trim_end();
    if trimmed.is_empty() {
        format!("{}\n", new_block.trim_end())
    } else {
        format!("{trimmed}\n\n{}\n", new_block.trim_end())
    }
}

// ── EventStore Resource Plane Methods ────────────────────────────────────────

impl EventStore {
    /// Register one validated skill directory into canonical storage (`<canonical_store_root>/<skill_name>`)
    /// and upsert `skills_registry`. Enforces `frontmatter.name == dir_name` when `frontmatter.name` is set,
    /// rejects symlinks/`..`, and redacts any embedded plaintext secrets inside `SKILL.md`!
    #[allow(clippy::too_many_arguments)]
    pub fn register_skill_directory(
        &mut self,
        source_skill_dir: &Path,
        canonical_skills_root: &Path,
        source_harness: &str,
        scope: &str,
        project_id: &str,
        now_ms: i64,
    ) -> Result<(SkillRegistryEntry, BTreeMap<String, usize>), StoreError> {
        let dir_sym = fs::symlink_metadata(source_skill_dir)?;
        if dir_sym.file_type().is_symlink() || !dir_sym.is_dir() {
            return Err(StoreError::Conflict(format!(
                "skill directory must be a real non-symlink directory: {}",
                source_skill_dir.display()
            )));
        }
        let raw_dir_name = source_skill_dir
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| StoreError::State("invalid skill directory name".into()))?;
        let safe_dir_name = sanitize_single_segment(raw_dir_name, "");
        if safe_dir_name.is_empty() || safe_dir_name != raw_dir_name {
            return Err(StoreError::Conflict(format!(
                "unsafe skill directory segment: {raw_dir_name}"
            )));
        }

        let skill_md_path = source_skill_dir.join("SKILL.md");
        if !skill_md_path.is_file() {
            return Err(StoreError::NotFound(format!(
                "SKILL.md missing in {}",
                source_skill_dir.display()
            )));
        }
        let raw_md = fs::read_to_string(&skill_md_path)?;
        let fm = parse_skill_frontmatter(&raw_md);
        if let Some(fm_name) = fm.get("name") {
            if !fm_name.is_empty() && fm_name != &safe_dir_name {
                return Err(StoreError::Conflict(format!(
                    "Agent Skills spec violation: SKILL.md frontmatter name '{fm_name}' != directory '{safe_dir_name}'"
                )));
            }
        }

        let mut found_files = Vec::new();
        collect_skill_files_recursive(source_skill_dir, source_skill_dir, &mut found_files)?;

        if !canonical_skills_root.exists() {
            fs::create_dir_all(canonical_skills_root)?;
            #[cfg(unix)]
            {
                let mut p = fs::metadata(canonical_skills_root)?.permissions();
                p.set_mode(0o700);
                let _ = fs::set_permissions(canonical_skills_root, p);
            }
        }
        let dst_skill_dir =
            verify_safe_relative_subpath(canonical_skills_root, Path::new(&safe_dir_name))?;

        let mut secret_counts: BTreeMap<String, usize> = BTreeMap::new();
        let mut file_entries = Vec::with_capacity(found_files.len());
        let mut prepared_files: Vec<(String, Vec<u8>)> = Vec::with_capacity(found_files.len());
        let mut manifest_buf = Vec::new();

        for (rel_posix, src_f) in found_files {
            let raw_bytes = fs::read(&src_f)?;
            let final_bytes = if rel_posix.ends_with(".md") {
                let txt = String::from_utf8_lossy(&raw_bytes);
                let (red, rc) = redact_text(&txt);
                for (k, c) in rc {
                    *secret_counts.entry(k).or_insert(0) += c;
                }
                red.into_bytes()
            } else {
                raw_bytes
            };
            let f_sha = sha256_hex(&final_bytes);
            manifest_buf.extend_from_slice(rel_posix.as_bytes());
            manifest_buf.push(b':');
            manifest_buf.extend_from_slice(f_sha.as_bytes());
            manifest_buf.push(b'\n');
            file_entries.push(SkillFileEntry {
                rel_path: rel_posix.clone(),
                sha256: f_sha,
                size_bytes: final_bytes.len() as u64,
            });
            prepared_files.push((rel_posix, final_bytes));
        }

        let manifest_sha256 = sha256_hex(&manifest_buf);
        let desc = fm.get("description").cloned().unwrap_or_default();
        let canonical_dir_str = dst_skill_dir.to_string_lossy().into_owned();

        // Fast-path: if an identical skill manifest & description are already persisted in
        // canonical storage and SQLite, skip redundant disk fsync writes & SQLite churn!
        let existing_match: Option<(String, String, String, String, i64)> = self
            .conn
            .query_row(
                "SELECT manifest_sha256, canonical_dir, description, source_harness, updated_at_ms
                 FROM skills_registry
                 WHERE skill_name = ?1 AND scope = ?2 AND project_id = ?3",
                params![safe_dir_name, scope, project_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .optional()?;
        if let Some((ex_sha, ex_dir, ex_desc, ex_harness, ex_updated)) = existing_match {
            if ex_sha == manifest_sha256
                && ex_dir == canonical_dir_str
                && ex_desc == desc
                && dst_skill_dir.join("SKILL.md").is_file()
            {
                return Ok((
                    SkillRegistryEntry {
                        skill_name: safe_dir_name,
                        scope: scope.into(),
                        project_id: project_id.into(),
                        source_harness: ex_harness,
                        canonical_dir: canonical_dir_str,
                        description: desc,
                        manifest_sha256,
                        files: file_entries,
                        frontmatter: fm,
                        updated_at_ms: ex_updated,
                    },
                    secret_counts,
                ));
            }
        }

        fs::create_dir_all(&dst_skill_dir)?;
        for (rel_posix, final_bytes) in prepared_files {
            let dst_f = verify_safe_relative_subpath(&dst_skill_dir, Path::new(&rel_posix))?;
            atomic_write_private(&dst_f, &final_bytes)?;
        }

        let files_json = serde_json::to_string(&file_entries).unwrap();
        let fm_json = serde_json::to_string(&fm).unwrap();

        self.conn.execute(
            "INSERT INTO skills_registry(
                skill_name, scope, project_id, source_harness, canonical_dir, description,
                manifest_sha256, files_json, frontmatter_json, updated_at_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
             ON CONFLICT(skill_name, scope, project_id) DO UPDATE SET
                source_harness = excluded.source_harness,
                canonical_dir = excluded.canonical_dir,
                description = excluded.description,
                manifest_sha256 = excluded.manifest_sha256,
                files_json = excluded.files_json,
                frontmatter_json = excluded.frontmatter_json,
                updated_at_ms = excluded.updated_at_ms",
            params![
                safe_dir_name,
                scope,
                project_id,
                source_harness,
                canonical_dir_str,
                desc,
                manifest_sha256,
                files_json,
                fm_json,
                now_ms
            ],
        )?;

        Ok((
            SkillRegistryEntry {
                skill_name: safe_dir_name,
                scope: scope.into(),
                project_id: project_id.into(),
                source_harness: source_harness.into(),
                canonical_dir: canonical_dir_str,
                description: desc,
                manifest_sha256,
                files: file_entries,
                frontmatter: fm,
                updated_at_ms: now_ms,
            },
            secret_counts,
        ))
    }

    pub fn list_skills(
        &self,
        scope: Option<&str>,
        project_id: Option<&str>,
    ) -> Result<Vec<SkillRegistryEntry>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT skill_name, scope, project_id, source_harness, canonical_dir, description,
                    manifest_sha256, files_json, frontmatter_json, updated_at_ms
             FROM skills_registry ORDER BY skill_name ASC, scope ASC",
        )?;
        let rows = stmt.query_map([], |r| {
            let fjson: String = r.get(7)?;
            let fmjson: String = r.get(8)?;
            Ok(SkillRegistryEntry {
                skill_name: r.get(0)?,
                scope: r.get(1)?,
                project_id: r.get(2)?,
                source_harness: r.get(3)?,
                canonical_dir: r.get(4)?,
                description: r.get(5)?,
                manifest_sha256: r.get(6)?,
                files: serde_json::from_str(&fjson).unwrap_or_default(),
                frontmatter: serde_json::from_str(&fmjson).unwrap_or_default(),
                updated_at_ms: r.get(9)?,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            let item = row?;
            if let Some(sc) = scope {
                if item.scope != sc {
                    continue;
                }
            }
            if let Some(pid) = project_id {
                if item.project_id != pid {
                    continue;
                }
            }
            out.push(item);
        }
        Ok(out)
    }

    fn sync_skills_into_dir(
        &mut self,
        skills: &[SkillRegistryEntry],
        target_skills_root: &Path,
        now_ms: i64,
    ) -> Result<(Vec<String>, usize, &'static str), StoreError> {
        fs::create_dir_all(target_skills_root)?;
        #[cfg(unix)]
        {
            let mut p = fs::metadata(target_skills_root)?.permissions();
            p.set_mode(0o700);
            let _ = fs::set_permissions(target_skills_root, p);
        }

        let mut deployed = Vec::new();
        let mut copied_files = 0usize;
        let mut observed_mode = "atomic_copy";

        for sk in skills {
            let src_dir = PathBuf::from(&sk.canonical_dir);
            if !src_dir.is_dir() {
                continue;
            }
            let dst_dir =
                verify_safe_relative_subpath(target_skills_root, Path::new(&sk.skill_name))?;
            fs::create_dir_all(&dst_dir)?;
            for fmeta in &sk.files {
                let src_f = verify_safe_relative_subpath(&src_dir, Path::new(&fmeta.rel_path))?;
                let dst_f = verify_safe_relative_subpath(&dst_dir, Path::new(&fmeta.rel_path))?;
                // Skip rewriting unchanged regular files to avoid spurious mtime churn / echo re-scans!
                if dst_f.is_file() {
                    if let Ok(sym) = fs::symlink_metadata(&dst_f) {
                        if !sym.file_type().is_symlink() {
                            if let Ok(existing_bytes) = fs::read(&dst_f) {
                                if sha256_hex(&existing_bytes) == fmeta.sha256 {
                                    continue;
                                }
                            }
                        }
                    }
                }
                let mode_used = deploy_file_cow_or_copy(&src_f, &dst_f)?;
                if mode_used == "apfs_clone_cow" {
                    observed_mode = "apfs_clone_cow";
                }
                copied_files += 1;
            }
            let dst_md = dst_dir.join("SKILL.md");
            if dst_md.is_file() {
                let digest = sha256_hex(&fs::read(&dst_md)?);
                let loc = dst_md.to_string_lossy().into_owned();
                self.conn.execute(
                    "INSERT INTO sync_echo_guards(native_locator, content_sha256, projected_sequence, recorded_at_ms)
                     VALUES (?1, ?2, 1, ?3)
                     ON CONFLICT(native_locator) DO UPDATE SET content_sha256 = excluded.content_sha256, recorded_at_ms = excluded.recorded_at_ms",
                    params![loc, digest, now_ms],
                )?;
            }
            deployed.push(sk.skill_name.clone());
        }
        Ok((deployed, copied_files, observed_mode))
    }

    /// Deploy registered skills into a target Harness root (`home_or_project_root`) using
    /// Antigravity-safe APFS Copy-on-Write (`clonefile`) or atomic `0600` regular-file copy!
    pub fn sync_skills_to_harness(
        &mut self,
        target_harness: &str,
        scope: &str,
        project_id: &str,
        target_base_root: &Path,
        now_ms: i64,
    ) -> Result<SkillSyncReport, StoreError> {
        let (user_rel, proj_rel) = harness_skill_rel_paths(target_harness).ok_or_else(|| {
            StoreError::State(format!(
                "unsupported skill sync target harness: {target_harness}"
            ))
        })?;
        let rel = if scope == "project" {
            proj_rel
        } else {
            user_rel
        };
        let target_skills_root = target_base_root.join(rel);
        let skills = self.list_skills(Some(scope), Some(project_id))?;
        let (deployed, mut copied_files, mut observed_mode) =
            self.sync_skills_into_dir(&skills, &target_skills_root, now_ms)?;

        // Also mirror user-scope skills into any existing T3-embedded Antigravity ACP profile
        // (`~/.t3/userdata/providers/antigravity/<hash>/config/skills`) when write-allowed (`V1` / `P0-3`)!
        if target_harness == "antigravity"
            && scope == "user"
            && crate::runtime_guards::is_live_t3_userdata_resource_write_allowed(target_base_root)
        {
            for profile_dir in t3_embedded_antigravity_profile_dirs(target_base_root) {
                let cfg_dir = profile_dir.join("config");
                if cfg_dir.is_dir() {
                    let (_, extra_copied, extra_mode) =
                        self.sync_skills_into_dir(&skills, &cfg_dir.join("skills"), now_ms)?;
                    copied_files += extra_copied;
                    if extra_mode == "apfs_clone_cow" {
                        observed_mode = "apfs_clone_cow";
                    }
                }
            }
        }

        Ok(SkillSyncReport {
            target_harness: target_harness.into(),
            target_skills_root: target_skills_root.to_string_lossy().into_owned(),
            deployed_skills: deployed,
            deploy_mode: observed_mode.into(),
            copied_files,
        })
    }

    /// Upsert one MCP server into `mcp_registry`, unconditionally stripping all credentials to `${ENV_VAR}`!
    #[allow(clippy::too_many_arguments)]
    pub fn upsert_mcp_server_raw(
        &mut self,
        server_name: &str,
        scope: &str,
        project_id: &str,
        source_harness: &str,
        spec: &Value,
        now_ms: i64,
    ) -> Result<(McpRegistryEntry, BTreeMap<String, usize>), StoreError> {
        let safe_name = sanitize_single_segment(server_name, "");
        if safe_name.is_empty() {
            return Err(StoreError::State("invalid empty MCP server_name".into()));
        }

        // OpenCode `"mcp"` uses `command: ["npx", "-y", "..."]` + `environment: {...}`; normalize cleanly!
        let (mut command, mut args): (Option<String>, Vec<String>) = match spec.get("command") {
            Some(Value::String(s)) => {
                let a = spec
                    .get("args")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|v| v.as_str().map(ToString::to_string))
                            .collect()
                    })
                    .unwrap_or_default();
                (Some(s.clone()), a)
            }
            Some(Value::Array(arr)) if !arr.is_empty() => {
                let strs: Vec<String> = arr
                    .iter()
                    .filter_map(|v| v.as_str().map(ToString::to_string))
                    .collect();
                if let Some((first, rest)) = strs.split_first() {
                    (Some(first.clone()), rest.to_vec())
                } else {
                    (None, Vec::new())
                }
            }
            _ => (None, Vec::new()),
        };

        let mut secret_counts: BTreeMap<String, usize> = BTreeMap::new();
        if let Some(ref mut cmd_str) = command {
            let (red, rc) = redact_text(cmd_str);
            *cmd_str = red;
            for (k, c) in rc {
                *secret_counts.entry(k).or_insert(0) += c;
            }
        }
        for arg in &mut args {
            let (red, rc) = redact_text(arg);
            *arg = red;
            for (k, c) in rc {
                *secret_counts.entry(k).or_insert(0) += c;
            }
        }

        let url = spec
            .get("url")
            .or_else(|| spec.get("serverUrl"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|u| !u.is_empty())
            .map(|u| {
                let (red, rc) = redact_text(u);
                for (k, c) in rc {
                    *secret_counts.entry(k).or_insert(0) += c;
                }
                red
            });

        if command.as_deref().map(str::trim).unwrap_or("").is_empty() {
            command = None;
        }
        if command.is_none() && url.is_none() {
            return Err(StoreError::State(format!(
                "invalid MCP server '{safe_name}': missing both non-empty command and url"
            )));
        }

        let transport = spec
            .get("type")
            .or_else(|| spec.get("transport"))
            .and_then(Value::as_str)
            .map(|t| if t == "local" { "stdio" } else { t })
            .unwrap_or_else(|| if command.is_some() { "stdio" } else { "http" })
            .to_string();

        let raw_env = spec.get("env").or_else(|| spec.get("environment"));
        let raw_hdr = spec.get("headers").or_else(|| spec.get("http_headers"));
        let (env_tpl, stripped_env, env_rc) = sanitize_mcp_mapping(raw_env);
        let (hdr_tpl, stripped_hdr, hdr_rc) = sanitize_mcp_mapping(raw_hdr);
        for (k, c) in env_rc {
            *secret_counts.entry(k).or_insert(0) += c;
        }
        for (k, c) in hdr_rc {
            *secret_counts.entry(k).or_insert(0) += c;
        }
        let mut stripped_all = stripped_env;
        stripped_all.extend(stripped_hdr);
        stripped_all.sort();
        stripped_all.dedup();

        let args_json = serde_json::to_string(&args).unwrap();
        let env_json = serde_json::to_string(&env_tpl).unwrap();
        let hdr_json = serde_json::to_string(&hdr_tpl).unwrap();
        let stripped_json = serde_json::to_string(&stripped_all).unwrap();

        self.conn.execute(
            "INSERT INTO mcp_registry(
                server_name, scope, project_id, source_harness, transport, command,
                args_json, url, env_template_json, headers_template_json, stripped_secret_keys_json, updated_at_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
             ON CONFLICT(server_name, scope, project_id) DO UPDATE SET
                source_harness = excluded.source_harness,
                transport = excluded.transport,
                command = excluded.command,
                args_json = excluded.args_json,
                url = excluded.url,
                env_template_json = excluded.env_template_json,
                headers_template_json = excluded.headers_template_json,
                stripped_secret_keys_json = excluded.stripped_secret_keys_json,
                updated_at_ms = excluded.updated_at_ms",
            params![
                safe_name,
                scope,
                project_id,
                source_harness,
                transport,
                command,
                args_json,
                url,
                env_json,
                hdr_json,
                stripped_json,
                now_ms
            ],
        )?;

        Ok((
            McpRegistryEntry {
                server_name: safe_name,
                scope: scope.into(),
                project_id: project_id.into(),
                source_harness: source_harness.into(),
                transport,
                command,
                args,
                url,
                env_template: env_tpl,
                headers_template: hdr_tpl,
                stripped_secret_keys: stripped_all,
                updated_at_ms: now_ms,
            },
            secret_counts,
        ))
    }

    pub fn list_mcp_servers(
        &self,
        scope: Option<&str>,
        project_id: Option<&str>,
    ) -> Result<Vec<McpRegistryEntry>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT server_name, scope, project_id, source_harness, transport, command,
                    args_json, url, env_template_json, headers_template_json, stripped_secret_keys_json, updated_at_ms
             FROM mcp_registry ORDER BY server_name ASC, scope ASC",
        )?;
        let rows = stmt.query_map([], |r| {
            let ajson: String = r.get(6)?;
            let ejson: String = r.get(8)?;
            let hjson: String = r.get(9)?;
            let sjson: String = r.get(10)?;
            Ok(McpRegistryEntry {
                server_name: r.get(0)?,
                scope: r.get(1)?,
                project_id: r.get(2)?,
                source_harness: r.get(3)?,
                transport: r.get(4)?,
                command: r.get(5)?,
                args: serde_json::from_str(&ajson).unwrap_or_default(),
                url: r.get(7)?,
                env_template: serde_json::from_str(&ejson).unwrap_or_default(),
                headers_template: serde_json::from_str(&hjson).unwrap_or_default(),
                stripped_secret_keys: serde_json::from_str(&sjson).unwrap_or_default(),
                updated_at_ms: r.get(11)?,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            let item = row?;
            if let Some(sc) = scope {
                if item.scope != sc {
                    continue;
                }
            }
            if let Some(pid) = project_id {
                if item.project_id != pid {
                    continue;
                }
            }
            out.push(item);
        }
        Ok(out)
    }

    /// Format-preserving surgical MCP config projection across JSON (`mcpServers` / OpenCode `mcp` / Zed `context_servers`),
    /// Codex TOML (`config.toml`), and Goose YAML (`config.yaml`)!
    pub fn sync_mcp_to_harness_config(
        &mut self,
        target_harness: &str,
        scope: &str,
        project_id: &str,
        config_path: &Path,
        now_ms: i64,
    ) -> Result<McpSyncReport, StoreError> {
        // P0-1 (`V1`): enforce live `~/.t3/userdata/` fence on every MCP config write (including direct IPC calls!)
        if !crate::runtime_guards::is_live_t3_userdata_resource_write_allowed(config_path) {
            crate::runtime_guards::reject_live_t3_userdata_write(config_path)?;
        }
        let servers: Vec<McpRegistryEntry> = self
            .list_mcp_servers(Some(scope), Some(project_id))?
            .into_iter()
            .filter(|srv| is_syncable_mcp_server_for_target(srv, target_harness))
            .collect();

        let (format_name, out_bytes, preserved_keys, servers_written) = match target_harness {
            "codex" | "codex-cli" | "codex-app" => {
                let existing = if config_path.is_file() {
                    fs::read_to_string(config_path)?
                } else {
                    String::new()
                };
                let unmanaged = strip_managed_block(
                    &existing,
                    "# BEGIN NEXUS_MEMORY_MCP",
                    "# END NEXUS_MEMORY_MCP",
                );
                let existing_tables = collect_existing_toml_mcp_servers(&unmanaged);
                let enabled_plugins = collect_enabled_codex_plugins(&unmanaged);
                let preserved = unmanaged
                    .lines()
                    .filter(|l| {
                        let t = l.trim();
                        !t.is_empty() && !t.starts_with('#') && t.contains('=')
                    })
                    .count();
                let mut lines = vec!["# BEGIN NEXUS_MEMORY_MCP".to_string()];
                let mut emitted = 0usize;
                for srv in &servers {
                    let safe_key: String = srv
                        .server_name
                        .chars()
                        .map(|c| {
                            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                                c
                            } else {
                                '_'
                            }
                        })
                        .collect();
                    // Never emit a duplicate `[mcp_servers.<key>]` table if the user already
                    // defined this server outside the Nexus managed block (breaks TOML parsing!)
                    // or if an enabled native Codex `[plugins."<name>@..."]` already provides it.
                    let norm_plugin_key = normalize_mcp_plugin_key(&srv.server_name);
                    if existing_tables.contains(&safe_key.to_ascii_lowercase())
                        || existing_tables.contains(&srv.server_name.to_ascii_lowercase())
                        || enabled_plugins.contains(&norm_plugin_key)
                    {
                        continue;
                    }
                    emitted += 1;
                    lines.push(format!("[mcp_servers.{safe_key}]"));
                    if let Some(ref cmd) = srv.command {
                        lines.push(format!("command = {}", serde_json::to_string(cmd).unwrap()));
                        lines.push(format!(
                            "args = {}",
                            serde_json::to_string(&srv.args).unwrap()
                        ));
                    }
                    if let Some(ref u) = srv.url {
                        lines.push(format!("url = {}", serde_json::to_string(u).unwrap()));
                    }
                    if !srv.env_template.is_empty() {
                        lines.push(format!("[mcp_servers.{safe_key}.env]"));
                        for (ek, ev) in &srv.env_template {
                            lines.push(format!("{ek} = {}", serde_json::to_string(ev).unwrap()));
                        }
                    }
                }
                lines.push("# END NEXUS_MEMORY_MCP".to_string());
                let merged = if emitted == 0 {
                    unmanaged
                } else {
                    replace_managed_block(
                        &existing,
                        "# BEGIN NEXUS_MEMORY_MCP",
                        "# END NEXUS_MEMORY_MCP",
                        &lines.join("\n"),
                    )
                };
                ("toml".to_string(), merged.into_bytes(), preserved, emitted)
            }
            "goose" => {
                let existing = if config_path.is_file() {
                    fs::read_to_string(config_path)?
                } else {
                    String::new()
                };
                let unmanaged = strip_managed_block(
                    &existing,
                    "# BEGIN NEXUS_MEMORY_MCP",
                    "# END NEXUS_MEMORY_MCP",
                );
                let has_unmanaged_extensions = unmanaged
                    .lines()
                    .any(|l| l.trim() == "extensions:" || l.starts_with("extensions:"));
                let preserved = unmanaged
                    .lines()
                    .filter(|l| {
                        let t = l.trim();
                        !t.is_empty() && !t.starts_with('#') && t.contains(':')
                    })
                    .count();
                let (merged, emitted) = if has_unmanaged_extensions || servers.is_empty() {
                    // Never emit a duplicate or empty top-level `extensions:` YAML key!
                    (unmanaged, 0usize)
                } else {
                    let mut lines = vec![
                        "# BEGIN NEXUS_MEMORY_MCP".to_string(),
                        "extensions:".to_string(),
                    ];
                    let mut count = 0usize;
                    for srv in &servers {
                        let safe_key = sanitize_single_segment(&srv.server_name, "mcp");
                        count += 1;
                        lines.push(format!("  {safe_key}:"));
                        lines.push(format!(
                            "    name: {}",
                            serde_json::to_string(&srv.server_name).unwrap()
                        ));
                        lines.push("    enabled: true".to_string());
                        if let Some(ref cmd) = srv.command {
                            lines.push("    type: stdio".to_string());
                            lines.push(format!("    cmd: {}", serde_json::to_string(cmd).unwrap()));
                            lines.push(format!(
                                "    args: {}",
                                serde_json::to_string(&srv.args).unwrap()
                            ));
                        } else if let Some(ref u) = srv.url {
                            lines.push("    type: sse".to_string());
                            lines.push(format!("    uri: {}", serde_json::to_string(u).unwrap()));
                        }
                        if !srv.env_template.is_empty() {
                            lines.push("    envs:".to_string());
                            for (ek, ev) in &srv.env_template {
                                lines.push(format!(
                                    "      {ek}: {}",
                                    serde_json::to_string(ev).unwrap()
                                ));
                            }
                        }
                    }
                    lines.push("# END NEXUS_MEMORY_MCP".to_string());
                    (
                        replace_managed_block(
                            &existing,
                            "# BEGIN NEXUS_MEMORY_MCP",
                            "# END NEXUS_MEMORY_MCP",
                            &lines.join("\n"),
                        ),
                        count,
                    )
                };
                ("yaml".to_string(), merged.into_bytes(), preserved, emitted)
            }
            _ => {
                let mcp_key = match target_harness {
                    "opencode" => "mcp",
                    "zed" => "context_servers",
                    _ => "mcpServers",
                };
                let raw_existing = if config_path.is_file() {
                    Some(fs::read(config_path)?)
                } else {
                    None
                };
                let mut root_map: Map<String, Value> = raw_existing
                    .as_deref()
                    .and_then(|b| std::str::from_utf8(b).ok())
                    .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
                    .and_then(|v| v.as_object().cloned())
                    .unwrap_or_default();
                let preserved = root_map.keys().filter(|k| k.as_str() != mcp_key).count();
                if servers.is_empty() {
                    let bytes = raw_existing.unwrap_or_default();
                    ("json".to_string(), bytes, preserved, 0usize)
                } else {
                    let target_dict = root_map
                        .entry(mcp_key)
                        .or_insert_with(|| Value::Object(Map::new()));
                    if !target_dict.is_object() {
                        *target_dict = Value::Object(Map::new());
                    }
                    // OpenCode stores MCP definitions directly at top-level `mcp.<name>`
                    // (NOT nested under `mcp.servers.<name>`).
                    let dict_mut = target_dict.as_object_mut().unwrap();

                    let mut inserted = 0usize;
                    for srv in &servers {
                        if dict_mut.contains_key(&srv.server_name) {
                            // Preserve pre-existing local MCP server entries in this target config so
                            // working user credentials/custom local args are NEVER clobbered!
                            continue;
                        }
                        let entry_val = if target_harness == "opencode" {
                            if let Some(ref cmd) = srv.command {
                                let mut cmd_vec = vec![cmd.clone()];
                                cmd_vec.extend(srv.args.clone());
                                let mut obj = Map::new();
                                obj.insert("type".into(), Value::String("local".into()));
                                obj.insert("command".into(), json!(cmd_vec));
                                obj.insert("enabled".into(), Value::Bool(true));
                                if !srv.env_template.is_empty() {
                                    obj.insert("environment".into(), json!(srv.env_template));
                                }
                                Value::Object(obj)
                            } else {
                                let mut obj = Map::new();
                                obj.insert("type".into(), Value::String("remote".into()));
                                if let Some(ref u) = srv.url {
                                    obj.insert("url".into(), Value::String(u.clone()));
                                }
                                obj.insert("enabled".into(), Value::Bool(true));
                                if !srv.headers_template.is_empty() {
                                    obj.insert("headers".into(), json!(srv.headers_template));
                                }
                                Value::Object(obj)
                            }
                        } else {
                            let mut obj = Map::new();
                            if let Some(ref cmd) = srv.command {
                                obj.insert("command".into(), Value::String(cmd.clone()));
                                obj.insert("args".into(), json!(srv.args));
                            }
                            if let Some(ref u) = srv.url {
                                obj.insert("url".into(), Value::String(u.clone()));
                            }
                            if !srv.env_template.is_empty() {
                                obj.insert("env".into(), json!(srv.env_template));
                            }
                            if !srv.headers_template.is_empty() {
                                obj.insert("headers".into(), json!(srv.headers_template));
                            }
                            Value::Object(obj)
                        };
                        dict_mut.insert(srv.server_name.clone(), entry_val);
                        inserted += 1;
                    }

                    if inserted == 0 {
                        if let Some(existing_bytes) = raw_existing {
                            ("json".to_string(), existing_bytes, preserved, 0usize)
                        } else {
                            let mut bytes =
                                serde_json::to_vec_pretty(&Value::Object(root_map)).unwrap();
                            bytes.push(b'\n');
                            ("json".to_string(), bytes, preserved, 0usize)
                        }
                    } else {
                        let mut bytes =
                            serde_json::to_vec_pretty(&Value::Object(root_map)).unwrap();
                        bytes.push(b'\n');
                        ("json".to_string(), bytes, preserved, inserted)
                    }
                }
            }
        };

        let digest = sha256_hex(&out_bytes);
        let locator = config_path.to_string_lossy().into_owned();
        if !out_bytes.is_empty() || config_path.is_file() {
            let already_same = config_path
                .is_file()
                .then(|| fs::read(config_path).ok())
                .flatten()
                .map(|b| sha256_hex(&b) == digest)
                .unwrap_or(false);
            if !already_same {
                self.maybe_record_auto_backup(config_path, now_ms);
                atomic_write_private(config_path, &out_bytes)?;
            }
            self.conn.execute(
                "INSERT INTO sync_echo_guards(native_locator, content_sha256, projected_sequence, recorded_at_ms, content_byte_len)
                 VALUES (?1, ?2, 1, ?3, ?4)
                 ON CONFLICT(native_locator) DO UPDATE SET
                    content_sha256 = excluded.content_sha256,
                    recorded_at_ms = excluded.recorded_at_ms,
                    content_byte_len = excluded.content_byte_len",
                params![locator, digest, now_ms, out_bytes.len() as i64],
            )?;
        }

        Ok(McpSyncReport {
            target_harness: target_harness.into(),
            config_path: locator,
            format: format_name,
            servers_written,
            preserved_unrelated_keys: preserved_keys,
            content_sha256: digest,
        })
    }

    /// Register a plugin in `plugins_registry`.
    /// Safety rule: `P2_hook` & `P3_native_ext` plugins ALWAYS start `enabled = false` until explicit `approve_plugin`!
    #[allow(clippy::too_many_arguments)]
    pub fn register_plugin(
        &mut self,
        plugin_id: &str,
        name: &str,
        tier: &str,
        runtime_family: &str,
        source_harness: &str,
        scope: &str,
        metadata: BTreeMap<String, Value>,
        now_ms: i64,
    ) -> Result<PluginRegistryEntry, StoreError> {
        if !matches!(tier, "P1_declarative" | "P2_hook" | "P3_native_ext") {
            return Err(StoreError::State(format!(
                "unsupported plugin tier: {tier}"
            )));
        }
        let initial_enabled = tier == "P1_declarative";
        let approved = if initial_enabled { Some(now_ms) } else { None };
        let meta_json = serde_json::to_string(&metadata).unwrap_or_else(|_| "{}".into());

        self.conn.execute(
            "INSERT INTO plugins_registry(
                plugin_id, name, tier, runtime_family, source_harness, scope,
                enabled, approved_at_ms, metadata_json, updated_at_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
             ON CONFLICT(plugin_id) DO UPDATE SET
                name = excluded.name,
                tier = excluded.tier,
                runtime_family = excluded.runtime_family,
                source_harness = excluded.source_harness,
                scope = excluded.scope,
                enabled = CASE
                    WHEN excluded.tier = 'P1_declarative' THEN 1
                    WHEN plugins_registry.tier = excluded.tier THEN plugins_registry.enabled
                    ELSE 0
                END,
                approved_at_ms = CASE
                    WHEN excluded.tier = 'P1_declarative' THEN COALESCE(plugins_registry.approved_at_ms, excluded.updated_at_ms)
                    WHEN plugins_registry.tier = excluded.tier THEN plugins_registry.approved_at_ms
                    ELSE NULL
                END,
                metadata_json = excluded.metadata_json,
                updated_at_ms = excluded.updated_at_ms",
            params![
                plugin_id,
                name,
                tier,
                runtime_family,
                source_harness,
                scope,
                if initial_enabled { 1 } else { 0 },
                approved,
                meta_json,
                now_ms
            ],
        )?;

        Ok(PluginRegistryEntry {
            plugin_id: plugin_id.into(),
            name: name.into(),
            tier: tier.into(),
            runtime_family: runtime_family.into(),
            source_harness: source_harness.into(),
            scope: scope.into(),
            enabled: initial_enabled,
            approved_at_ms: approved,
            metadata,
            updated_at_ms: now_ms,
        })
    }

    pub fn approve_plugin(
        &mut self,
        plugin_id: &str,
        enabled: bool,
        now_ms: i64,
    ) -> Result<PluginRegistryEntry, StoreError> {
        let updated = self.conn.execute(
            "UPDATE plugins_registry
             SET enabled = ?1,
                 approved_at_ms = CASE WHEN ?1 = 1 THEN ?2 ELSE approved_at_ms END,
                 updated_at_ms = ?2
             WHERE plugin_id = ?3",
            params![if enabled { 1 } else { 0 }, now_ms, plugin_id],
        )?;
        if updated == 0 {
            return Err(StoreError::NotFound(format!(
                "unknown plugin_id: {plugin_id}"
            )));
        }
        self.list_plugins()?
            .into_iter()
            .find(|p| p.plugin_id == plugin_id)
            .ok_or_else(|| StoreError::NotFound(plugin_id.into()))
    }

    pub fn list_plugins(&self) -> Result<Vec<PluginRegistryEntry>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT plugin_id, name, tier, runtime_family, source_harness, scope,
                    enabled, approved_at_ms, metadata_json, updated_at_ms
             FROM plugins_registry ORDER BY plugin_id ASC",
        )?;
        let rows = stmt.query_map([], |r| {
            let en: i64 = r.get(6)?;
            let mjson: String = r.get(8)?;
            Ok(PluginRegistryEntry {
                plugin_id: r.get(0)?,
                name: r.get(1)?,
                tier: r.get(2)?,
                runtime_family: r.get(3)?,
                source_harness: r.get(4)?,
                scope: r.get(5)?,
                enabled: en != 0,
                approved_at_ms: r.get(7)?,
                metadata: serde_json::from_str(&mjson).unwrap_or_default(),
                updated_at_ms: r.get(9)?,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// Upsert a canonical Markdown rule / instruction file (`CLAUDE.md` / `AGENTS.md` / `GEMINI.md` / etc.),
    /// redacting any embedded secrets before persistence.
    pub fn upsert_rule_raw(
        &mut self,
        rule_key: &str,
        scope: &str,
        project_id: &str,
        source_harness: &str,
        raw_md: &str,
        now_ms: i64,
    ) -> Result<(RuleRegistryEntry, BTreeMap<String, usize>), StoreError> {
        let (redacted, rc) = redact_text(raw_md);
        let digest = sha256_hex(redacted.as_bytes());
        self.conn.execute(
            "INSERT INTO rules_registry(
                rule_key, scope, project_id, source_harness, content_md, content_sha256, updated_at_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(rule_key, scope, project_id) DO UPDATE SET
                source_harness = excluded.source_harness,
                content_md = excluded.content_md,
                content_sha256 = excluded.content_sha256,
                updated_at_ms = excluded.updated_at_ms",
            params![
                rule_key,
                scope,
                project_id,
                source_harness,
                redacted,
                digest,
                now_ms
            ],
        )?;
        Ok((
            RuleRegistryEntry {
                rule_key: rule_key.into(),
                scope: scope.into(),
                project_id: project_id.into(),
                source_harness: source_harness.into(),
                content_md: redacted,
                content_sha256: digest,
                updated_at_ms: now_ms,
            },
            rc,
        ))
    }

    pub fn list_rules(
        &self,
        scope: Option<&str>,
        project_id: Option<&str>,
    ) -> Result<Vec<RuleRegistryEntry>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT rule_key, scope, project_id, source_harness, content_md, content_sha256, updated_at_ms
             FROM rules_registry ORDER BY rule_key ASC, scope ASC",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(RuleRegistryEntry {
                rule_key: r.get(0)?,
                scope: r.get(1)?,
                project_id: r.get(2)?,
                source_harness: r.get(3)?,
                content_md: r.get(4)?,
                content_sha256: r.get(5)?,
                updated_at_ms: r.get(6)?,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            let item = row?;
            if let Some(sc) = scope {
                if item.scope != sc {
                    continue;
                }
            }
            if let Some(pid) = project_id {
                if item.project_id != pid {
                    continue;
                }
            }
            out.push(item);
        }
        Ok(out)
    }

    /// Project the canonical rule for `(scope, project_id)` into `target_harness` with auto-backup & echo guard.
    pub fn sync_rules_to_harness(
        &mut self,
        target_harness: &str,
        scope: &str,
        project_id: &str,
        target_base_root: &Path,
        now_ms: i64,
    ) -> Result<Option<RuleSyncReport>, StoreError> {
        let Some((u_rel, p_rel)) = harness_rules_rel_paths(target_harness) else {
            return Ok(None);
        };
        let rules = self.list_rules(Some(scope), Some(project_id))?;
        let Some(primary) = rules.into_iter().next() else {
            return Ok(None);
        };
        let rule_path = target_base_root.join(if scope == "project" { p_rel } else { u_rel });
        let out_bytes = primary.content_md.as_bytes();
        let digest = sha256_hex(out_bytes);
        let already_same = rule_path
            .is_file()
            .then(|| fs::read(&rule_path).ok())
            .flatten()
            .map(|b| sha256_hex(&b) == digest)
            .unwrap_or(false);
        if !already_same {
            self.maybe_record_auto_backup(&rule_path, now_ms);
            atomic_write_private(&rule_path, out_bytes)?;
        }
        let locator = rule_path.to_string_lossy().into_owned();
        self.conn.execute(
            "INSERT INTO sync_echo_guards(native_locator, content_sha256, projected_sequence, recorded_at_ms, content_byte_len)
             VALUES (?1, ?2, 1, ?3, ?4)
             ON CONFLICT(native_locator) DO UPDATE SET
                content_sha256 = excluded.content_sha256,
                recorded_at_ms = excluded.recorded_at_ms,
                content_byte_len = excluded.content_byte_len",
            params![locator, digest, now_ms, out_bytes.len() as i64],
        )?;
        let mut any_changed = !already_same;
        if target_harness == "antigravity"
            && scope == "user"
            && crate::runtime_guards::is_live_t3_userdata_resource_write_allowed(target_base_root)
        {
            for profile_dir in t3_embedded_antigravity_profile_dirs(target_base_root) {
                let p_rule = profile_dir.join("GEMINI.md");
                let same = p_rule
                    .is_file()
                    .then(|| fs::read(&p_rule).ok())
                    .flatten()
                    .map(|b| sha256_hex(&b) == digest)
                    .unwrap_or(false);
                if !same {
                    self.maybe_record_auto_backup(&p_rule, now_ms);
                    atomic_write_private(&p_rule, out_bytes)?;
                    any_changed = true;
                }
                let p_loc = p_rule.to_string_lossy().into_owned();
                let _ = self.conn.execute(
                    "INSERT INTO sync_echo_guards(native_locator, content_sha256, projected_sequence, recorded_at_ms, content_byte_len)
                     VALUES (?1, ?2, 1, ?3, ?4)
                     ON CONFLICT(native_locator) DO UPDATE SET
                        content_sha256 = excluded.content_sha256,
                        recorded_at_ms = excluded.recorded_at_ms,
                        content_byte_len = excluded.content_byte_len",
                    params![p_loc, digest, now_ms, out_bytes.len() as i64],
                );
            }
        }
        Ok(Some(RuleSyncReport {
            target_harness: target_harness.into(),
            rule_path: locator,
            content_sha256: digest,
            changed: any_changed,
        }))
    }

    /// Safely install `nexus-hook` lifecycle hooks into a Harness JSON config (`settings.json` / `hooks.json`),
    /// taking a deduplicated pristine backup first and preserving all unrelated user settings!
    /// Non-destructively deep-merge Nexus lifecycle hooks into a Harness JSON config while
    /// preserving all unrelated keys AND all pre-existing non-Nexus user hooks (e.g. RTK, Gemini
    /// `BeforeTool`, custom user commands) in every event array!
    pub fn install_harness_hooks(
        &mut self,
        target_harness: &str,
        config_path: &Path,
        nexus_hook_bin: &Path,
        socket_path: &Path,
        now_ms: i64,
    ) -> Result<Value, StoreError> {
        let mut root_map: Map<String, Value> = if config_path.is_file() {
            let raw = fs::read_to_string(config_path)?;
            serde_json::from_str::<Value>(&raw)
                .ok()
                .and_then(|v| v.as_object().cloned())
                .unwrap_or_default()
        } else {
            Map::new()
        };
        let hooks_block = crate::adapters::build_harness_hooks_config(
            target_harness,
            nexus_hook_bin,
            socket_path,
        );
        if let Some(new_hooks_obj) = hooks_block.get("hooks").and_then(Value::as_object) {
            let hooks_entry = root_map
                .entry("hooks".to_string())
                .or_insert_with(|| Value::Object(Map::new()));
            if !hooks_entry.is_object() {
                *hooks_entry = Value::Object(Map::new());
            }
            let hooks_map = hooks_entry.as_object_mut().unwrap();
            for (ev_name, ev_val) in new_hooks_obj {
                let new_items = ev_val.as_array().cloned().unwrap_or_default();
                let arr_entry = hooks_map
                    .entry(ev_name.clone())
                    .or_insert_with(|| Value::Array(Vec::new()));
                if !arr_entry.is_array() {
                    *arr_entry = Value::Array(Vec::new());
                }
                let arr = arr_entry.as_array_mut().unwrap();
                // Idempotent: replace only previous `nexus-hook` entries, preserving all user hooks!
                arr.retain(|item| !is_nexus_hook_entry(item));
                arr.extend(new_items);
            }
        }
        let mut out_bytes = serde_json::to_vec_pretty(&Value::Object(root_map))
            .map_err(|e| StoreError::State(format!("serialize hooks config: {e}")))?;
        out_bytes.push(b'\n');
        self.maybe_record_auto_backup(config_path, now_ms);
        atomic_write_private(config_path, &out_bytes)?;
        Ok(json!({
            "installed": true,
            "target_harness": target_harness,
            "config_path": config_path.to_string_lossy(),
            "bytes_written": out_bytes.len()
        }))
    }

    /// Surgically remove ONLY Nexus (`nexus-hook`) entries from a Harness JSON config while
    /// preserving all unrelated keys AND all non-Nexus user hooks!
    pub fn uninstall_harness_hooks(
        &mut self,
        config_path: &Path,
        now_ms: i64,
    ) -> Result<Value, StoreError> {
        if !config_path.is_file() {
            return Ok(json!({"uninstalled": false, "reason": "config_not_found"}));
        }
        let raw = fs::read_to_string(config_path)?;
        let mut root_map = serde_json::from_str::<Value>(&raw)
            .ok()
            .and_then(|v| v.as_object().cloned())
            .unwrap_or_default();
        let mut removed = false;
        let mut drop_hooks_key = false;
        if let Some(hooks_obj) = root_map.get_mut("hooks").and_then(Value::as_object_mut) {
            let mut empty_events = Vec::new();
            for (ev_name, ev_val) in hooks_obj.iter_mut() {
                if let Some(arr) = ev_val.as_array_mut() {
                    let before = arr.len();
                    arr.retain(|item| !is_nexus_hook_entry(item));
                    if arr.len() < before {
                        removed = true;
                    }
                    if arr.is_empty() {
                        empty_events.push(ev_name.clone());
                    }
                }
            }
            for ev in empty_events {
                hooks_obj.remove(&ev);
            }
            if hooks_obj.is_empty() {
                drop_hooks_key = true;
            }
        }
        if drop_hooks_key {
            root_map.remove("hooks");
        }
        if removed {
            let mut out_bytes = serde_json::to_vec_pretty(&Value::Object(root_map))
                .map_err(|e| StoreError::State(format!("serialize hooks uninstall: {e}")))?;
            out_bytes.push(b'\n');
            self.maybe_record_auto_backup(config_path, now_ms);
            atomic_write_private(config_path, &out_bytes)?;
        }
        Ok(json!({
            "uninstalled": removed,
            "config_path": config_path.to_string_lossy()
        }))
    }

    /// Remove a Skill from canonical `skills_registry` AND safely delete its deployed copies across
    /// all matching `resource_watch_roots` (strictly contained, zero symlink escape!).
    pub fn remove_skill_and_propagate(
        &mut self,
        skill_name: &str,
        scope: &str,
        project_id: &str,
    ) -> Result<Value, StoreError> {
        let safe_name = sanitize_single_segment(skill_name, "");
        if safe_name.is_empty() || safe_name != skill_name {
            return Err(StoreError::Conflict(format!(
                "unsafe skill_name for removal: {skill_name}"
            )));
        }
        let deleted_rows = self.conn.execute(
            "DELETE FROM skills_registry WHERE skill_name = ?1 AND scope = ?2 AND project_id = ?3",
            params![safe_name, scope, project_id],
        )?;
        let mut removed_paths = Vec::new();
        for rw in self.list_resource_watch_roots()? {
            if rw.scope != scope || rw.project_id != project_id {
                continue;
            }
            let base = PathBuf::from(&rw.base_root);
            let is_proj = rw.scope == "project";
            for h in &rw.harnesses {
                if let Some((u_rel, p_rel)) = harness_skill_rel_paths(h) {
                    let sroot = base.join(if is_proj { p_rel } else { u_rel });
                    if sroot.is_dir() {
                        if let Ok(target_dir) =
                            verify_safe_relative_subpath(&sroot, Path::new(&safe_name))
                        {
                            if target_dir.is_dir() && fs::remove_dir_all(&target_dir).is_ok() {
                                removed_paths.push(target_dir.to_string_lossy().into_owned());
                            }
                        }
                    }
                }
                if !is_proj
                    && h == "antigravity"
                    && crate::runtime_guards::is_live_t3_userdata_resource_write_allowed(&base)
                {
                    for profile_dir in t3_embedded_antigravity_profile_dirs(&base) {
                        let psroot = profile_dir.join("config").join("skills");
                        if psroot.is_dir() {
                            if let Ok(target_dir) =
                                verify_safe_relative_subpath(&psroot, Path::new(&safe_name))
                            {
                                if target_dir.is_dir() && fs::remove_dir_all(&target_dir).is_ok() {
                                    removed_paths.push(target_dir.to_string_lossy().into_owned());
                                }
                            }
                        }
                    }
                }
            }
            let canon_root = PathBuf::from(&rw.canonical_skills_root);
            if canon_root.is_dir() {
                if let Ok(cdir) = verify_safe_relative_subpath(&canon_root, Path::new(&safe_name)) {
                    if cdir.is_dir() {
                        let _ = fs::remove_dir_all(&cdir);
                    }
                }
            }
        }
        Ok(json!({
            "skill_name": safe_name,
            "registry_rows_deleted": deleted_rows,
            "removed_paths": removed_paths
        }))
    }

    /// Remove an MCP server from canonical `mcp_registry` AND re-project all matching `resource_watch_roots`
    /// (surgically removing the server from JSON `mcpServers`/`mcp`/`context_servers` and rewriting TOML/YAML).
    pub fn remove_mcp_and_propagate(
        &mut self,
        server_name: &str,
        scope: &str,
        project_id: &str,
        now_ms: i64,
    ) -> Result<Value, StoreError> {
        let deleted_rows = self.conn.execute(
            "DELETE FROM mcp_registry WHERE server_name = ?1 AND scope = ?2 AND project_id = ?3",
            params![server_name, scope, project_id],
        )?;
        let mut updated_configs = Vec::new();
        for rw in self.list_resource_watch_roots()? {
            if rw.scope != scope || rw.project_id != project_id {
                continue;
            }
            let base = PathBuf::from(&rw.base_root);
            let is_proj = rw.scope == "project";
            for h in &rw.harnesses {
                let Some((u_rel, p_rel)) = harness_mcp_config_rel_paths(h) else {
                    continue;
                };
                let mut cfg_paths = vec![base.join(if is_proj { p_rel } else { u_rel })];
                if !is_proj
                    && h == "antigravity"
                    && crate::runtime_guards::is_live_t3_userdata_resource_write_allowed(&base)
                {
                    for profile_dir in t3_embedded_antigravity_profile_dirs(&base) {
                        cfg_paths.push(profile_dir.join("config").join("mcp_config.json"));
                    }
                }
                for cfg_path in cfg_paths {
                    if !cfg_path.is_file() {
                        continue;
                    }
                    if matches!(h.as_str(), "codex" | "codex-cli" | "codex-app" | "goose") {
                        // TOML / YAML managed block regenerates cleanly from remaining `mcp_registry` entries!
                        if self
                            .sync_mcp_to_harness_config(h, scope, project_id, &cfg_path, now_ms)
                            .is_ok()
                        {
                            updated_configs.push(cfg_path.to_string_lossy().into_owned());
                        }
                    } else if let Ok(raw) = fs::read_to_string(&cfg_path) {
                        if let Ok(Value::Object(mut root_map)) = serde_json::from_str::<Value>(&raw)
                        {
                            let mcp_key = match h.as_str() {
                                "opencode" => "mcp",
                                "zed" => "context_servers",
                                _ => "mcpServers",
                            };
                            let removed_entry = root_map
                                .get_mut(mcp_key)
                                .and_then(Value::as_object_mut)
                                .map(|m| {
                                    let top = m.remove(server_name).is_some();
                                    let nested = m
                                        .get_mut("servers")
                                        .and_then(Value::as_object_mut)
                                        .and_then(|s| s.remove(server_name))
                                        .is_some();
                                    top || nested
                                })
                                .unwrap_or(false);
                            if removed_entry {
                                let mut bytes =
                                    serde_json::to_vec_pretty(&Value::Object(root_map)).unwrap();
                                bytes.push(b'\n');
                                self.maybe_record_auto_backup(&cfg_path, now_ms);
                                if atomic_write_private(&cfg_path, &bytes).is_ok() {
                                    updated_configs.push(cfg_path.to_string_lossy().into_owned());
                                }
                            }
                        }
                    }
                }
            }
        }
        Ok(json!({
            "server_name": server_name,
            "registry_rows_deleted": deleted_rows,
            "updated_configs": updated_configs
        }))
    }

    /// Remove a Rule from `rules_registry` AND remove synced rule files across matching watch roots.
    pub fn remove_rule_and_propagate(
        &mut self,
        rule_key: &str,
        scope: &str,
        project_id: &str,
    ) -> Result<Value, StoreError> {
        let deleted_rows = self.conn.execute(
            "DELETE FROM rules_registry WHERE rule_key = ?1 AND scope = ?2 AND project_id = ?3",
            params![rule_key, scope, project_id],
        )?;
        let mut removed_files = Vec::new();
        for rw in self.list_resource_watch_roots()? {
            if rw.scope != scope || rw.project_id != project_id {
                continue;
            }
            let base = PathBuf::from(&rw.base_root);
            let is_proj = rw.scope == "project";
            for h in &rw.harnesses {
                if let Some((u_rel, p_rel)) = harness_rules_rel_paths(h) {
                    let rp = base.join(if is_proj { p_rel } else { u_rel });
                    if rp.is_file() && fs::remove_file(&rp).is_ok() {
                        removed_files.push(rp.to_string_lossy().into_owned());
                    }
                }
                if !is_proj
                    && h == "antigravity"
                    && crate::runtime_guards::is_live_t3_userdata_resource_write_allowed(&base)
                {
                    for profile_dir in t3_embedded_antigravity_profile_dirs(&base) {
                        let prp = profile_dir.join("GEMINI.md");
                        if prp.is_file() && fs::remove_file(&prp).is_ok() {
                            removed_files.push(prp.to_string_lossy().into_owned());
                        }
                    }
                }
            }
        }
        Ok(json!({
            "rule_key": rule_key,
            "registry_rows_deleted": deleted_rows,
            "removed_files": removed_files
        }))
    }

    /// Scan user home and/or workspace project directory for Skills, MCP configs (JSON + Codex TOML + Goose YAML),
    /// Rules (`CLAUDE.md`/`AGENTS.md`/`GEMINI.md`/etc.), and Plugins using **newest-mtime-wins (LWW)** ordering!
    pub fn scan_and_register_resources(
        &mut self,
        home_root: Option<&Path>,
        project_root: Option<&Path>,
        canonical_skills_root: &Path,
        project_id: &str,
        now_ms: i64,
    ) -> Result<ResourceScanReport, StoreError> {
        let mut skills_cnt = 0usize;
        let mut mcp_cnt = 0usize;
        let mut plugins_cnt = 0usize;
        let mut rules_cnt = 0usize;
        let mut redacted_counts: BTreeMap<String, usize> = BTreeMap::new();
        let mut skipped = Vec::new();

        let skill_harnesses = [
            "claude-code",
            "codex",
            "antigravity",
            "cursor",
            "windsurf",
            "opencode",
            "cline",
            "roo",
            "dsh",
            "gemini-cli",
            "pi",
            "goose",
            "kiro",
            "zed",
            "workbuddy",
            "t3code",
        ];

        // 1. Collect all skill candidates & sort ascending by mtime so newest edited harness ALWAYS wins!
        let mut skill_candidates: Vec<(u128, &str, &str, &str, PathBuf)> = Vec::new();
        let mut seen_skill_dirs = std::collections::HashSet::new();
        let trusted_library_roots: Vec<PathBuf> = home_root
            .map(|hroot| {
                let raw = [
                    hroot
                        .join(".config")
                        .join("magpie")
                        .join("library")
                        .join("skills"),
                    hroot.join(".gemini").join("config").join("skills"),
                    hroot.join(".gemini").join("config").join("plugins"),
                ];
                let mut out = Vec::new();
                for p in raw {
                    out.push(p.clone());
                    if let Ok(canon) = fs::canonicalize(&p) {
                        if canon != p {
                            out.push(canon);
                        }
                    }
                }
                out
            })
            .unwrap_or_default();
        let resolve_scan_skill_dir = |candidate: PathBuf, from_trusted_library: bool| -> PathBuf {
            if let Ok(sm) = fs::symlink_metadata(&candidate) {
                if sm.file_type().is_symlink() {
                    let first_hop_trusted = from_trusted_library
                        || fs::read_link(&candidate)
                            .ok()
                            .map(|target| {
                                let resolved_hop = if target.is_absolute() {
                                    target
                                } else {
                                    candidate
                                        .parent()
                                        .map(|p| p.join(&target))
                                        .unwrap_or(target)
                                };
                                trusted_library_roots
                                    .iter()
                                    .any(|r| resolved_hop.starts_with(r))
                            })
                            .unwrap_or(false);
                    if first_hop_trusted {
                        if let Ok(real) = fs::canonicalize(&candidate) {
                            let skill_md = real.join("SKILL.md");
                            let md_ok = fs::symlink_metadata(&skill_md)
                                .map(|m| m.is_file() && !m.file_type().is_symlink())
                                .unwrap_or(false);
                            if real.is_dir() && md_ok {
                                return real;
                            }
                        }
                    }
                }
            }
            candidate
        };
        if let Some(hroot) = home_root {
            for (extra_harness, extra_dir) in [
                (
                    "magpie-library",
                    hroot
                        .join(".config")
                        .join("magpie")
                        .join("library")
                        .join("skills"),
                ),
                (
                    "antigravity",
                    hroot.join(".gemini").join("config").join("skills"),
                ),
            ] {
                if extra_dir.is_dir() {
                    if let Ok(rd) = fs::read_dir(&extra_dir) {
                        for ent in rd.flatten() {
                            let child = resolve_scan_skill_dir(ent.path(), true);
                            if seen_skill_dirs.insert(child.clone()) {
                                skill_candidates.push((
                                    dir_latest_mtime_nanos(&child),
                                    extra_harness,
                                    "user",
                                    "",
                                    child,
                                ));
                            }
                        }
                    }
                }
            }
        }
        for harness in skill_harnesses {
            let Some((user_rel, proj_rel)) = harness_skill_rel_paths(harness) else {
                continue;
            };
            if let Some(hroot) = home_root {
                let sdir = hroot.join(user_rel);
                if sdir.is_dir() {
                    if let Ok(rd) = fs::read_dir(&sdir) {
                        for ent in rd.flatten() {
                            let child = resolve_scan_skill_dir(ent.path(), false);
                            if seen_skill_dirs.insert(child.clone()) {
                                skill_candidates.push((
                                    dir_latest_mtime_nanos(&child),
                                    harness,
                                    "user",
                                    "",
                                    child,
                                ));
                            }
                        }
                    }
                }
                if harness == "antigravity" {
                    for profile_dir in t3_embedded_antigravity_profile_dirs(hroot) {
                        let psdir = profile_dir.join("config").join("skills");
                        if psdir.is_dir() {
                            if let Ok(rd) = fs::read_dir(&psdir) {
                                for ent in rd.flatten() {
                                    let child = resolve_scan_skill_dir(ent.path(), false);
                                    if seen_skill_dirs.insert(child.clone()) {
                                        skill_candidates.push((
                                            dir_latest_mtime_nanos(&child),
                                            "antigravity",
                                            "user",
                                            "",
                                            child,
                                        ));
                                    }
                                }
                            }
                        }
                    }
                }
            }
            if let Some(proot) = project_root {
                let sdir = proot.join(proj_rel);
                if sdir.is_dir() {
                    if let Ok(rd) = fs::read_dir(&sdir) {
                        for ent in rd.flatten() {
                            let child = ent.path();
                            if seen_skill_dirs.insert(child.clone()) {
                                skill_candidates.push((
                                    dir_latest_mtime_nanos(&child),
                                    harness,
                                    "project",
                                    project_id,
                                    child,
                                ));
                            }
                        }
                    }
                }
            }
        }
        skill_candidates.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.4.cmp(&b.4)));
        // Deduplicate by (scope, project_id, skill_name) keeping the newest mtime winner so
        // identical copies mirrored across 6+ harnesses are registered once instead of 6x!
        type SkillWinner<'a> = (&'a str, &'a str, &'a str, PathBuf);
        let mut winning_skills: BTreeMap<(String, String, String), SkillWinner<'_>> =
            BTreeMap::new();
        for (_, harness, scope, pid, child) in skill_candidates {
            if let Some(name) = child.file_name().and_then(|n| n.to_str()) {
                if child.join("SKILL.md").is_file() {
                    winning_skills.insert(
                        (scope.to_string(), pid.to_string(), name.to_string()),
                        (harness, scope, pid, child),
                    );
                } else {
                    // Preserve diagnostics for invalid/missing-SKILL.md candidates once
                    winning_skills
                        .entry((scope.to_string(), pid.to_string(), name.to_string()))
                        .or_insert((harness, scope, pid, child));
                }
            }
        }
        for (_, (harness, scope, pid, child)) in winning_skills {
            match self.register_skill_directory(
                &child,
                canonical_skills_root,
                harness,
                scope,
                pid,
                now_ms,
            ) {
                Ok((_, rc)) => {
                    skills_cnt += 1;
                    for (k, c) in rc {
                        *redacted_counts.entry(k).or_insert(0) += c;
                    }
                }
                Err(err) => {
                    skipped.push(format!("{}: {err}", child.display()));
                }
            }
        }

        // 2. Collect ALL MCP + Plugin configs (JSON + Codex TOML + Goose YAML) across ALL harnesses
        //    and sort ascending by mtime so newest edit ALWAYS wins!
        enum McpFormat {
            Json,
            CodexToml,
            GooseYaml,
        }
        let mut mcp_targets: Vec<(u128, McpFormat, &str, &str, &str, PathBuf)> = Vec::new();
        let mut push_mcp = |fmt: McpFormat,
                            harness: &'static str,
                            scope: &'static str,
                            pid: &'static str,
                            p: PathBuf| {
            if p.is_file() {
                mcp_targets.push((path_mtime_nanos(&p), fmt, harness, scope, pid, p));
            }
        };
        if let Some(hroot) = home_root {
            push_mcp(
                McpFormat::Json,
                "claude-code",
                "user",
                "",
                hroot.join(".claude.json"),
            );
            push_mcp(
                McpFormat::Json,
                "claude-code",
                "user",
                "",
                hroot.join(".claude").join("settings.json"),
            );
            push_mcp(
                McpFormat::CodexToml,
                "codex",
                "user",
                "",
                hroot.join(".codex").join("config.toml"),
            );
            push_mcp(
                McpFormat::Json,
                "antigravity",
                "user",
                "",
                hroot.join(".gemini").join("config").join("mcp_config.json"),
            );
            push_mcp(
                McpFormat::Json,
                "antigravity",
                "user",
                "",
                hroot
                    .join(".gemini")
                    .join("antigravity")
                    .join("mcp_config.json"),
            );
            let t3_ag_profiles = hroot
                .join(".t3")
                .join("userdata")
                .join("providers")
                .join("antigravity");
            if let Ok(rd) = fs::read_dir(&t3_ag_profiles) {
                for ent in rd.flatten() {
                    let p = ent.path().join("config").join("mcp_config.json");
                    push_mcp(McpFormat::Json, "antigravity", "user", "", p);
                }
            }
            push_mcp(
                McpFormat::Json,
                "gemini-cli",
                "user",
                "",
                hroot.join(".gemini").join("settings.json"),
            );
            push_mcp(
                McpFormat::Json,
                "opencode",
                "user",
                "",
                hroot.join(".config").join("opencode").join("opencode.json"),
            );
            push_mcp(
                McpFormat::Json,
                "pi",
                "user",
                "",
                hroot.join(".pi").join("agent").join("mcp.json"),
            );
            push_mcp(
                McpFormat::Json,
                "workbuddy",
                "user",
                "",
                hroot.join(".workbuddy").join("mcp.json"),
            );
            push_mcp(
                McpFormat::Json,
                "t3code",
                "user",
                "",
                hroot.join(".t3").join("settings.json"),
            );
            push_mcp(
                McpFormat::Json,
                "cursor",
                "user",
                "",
                hroot.join(".cursor").join("mcp.json"),
            );
            push_mcp(
                McpFormat::Json,
                "windsurf",
                "user",
                "",
                hroot
                    .join(".codeium")
                    .join("windsurf")
                    .join("mcp_config.json"),
            );
            push_mcp(
                McpFormat::Json,
                "kiro",
                "user",
                "",
                hroot.join(".kiro").join("settings").join("mcp.json"),
            );
            push_mcp(
                McpFormat::Json,
                "zed",
                "user",
                "",
                hroot.join(".config").join("zed").join("settings.json"),
            );
            push_mcp(
                McpFormat::Json,
                "cline-roo",
                "user",
                "",
                hroot.join(".cline").join("cline_mcp_settings.json"),
            );
            push_mcp(
                McpFormat::GooseYaml,
                "goose",
                "user",
                "",
                hroot.join(".config").join("goose").join("config.yaml"),
            );
        }
        let mut proj_mcp_targets: Vec<(u128, McpFormat, &str, PathBuf)> = Vec::new();
        if let Some(proot) = project_root {
            let candidates = [
                (McpFormat::Json, "claude-code", proot.join(".mcp.json")),
                (
                    McpFormat::Json,
                    "claude-code",
                    proot.join(".claude").join("settings.json"),
                ),
                (
                    McpFormat::CodexToml,
                    "codex",
                    proot.join(".codex").join("config.toml"),
                ),
                (
                    McpFormat::Json,
                    "antigravity",
                    proot.join(".gemini").join("mcp_config.json"),
                ),
                (
                    McpFormat::Json,
                    "gemini-cli",
                    proot.join(".gemini").join("settings.json"),
                ),
                (McpFormat::Json, "opencode", proot.join("opencode.json")),
                (McpFormat::Json, "pi", proot.join(".pi").join("mcp.json")),
                (
                    McpFormat::Json,
                    "workbuddy",
                    proot.join(".workbuddy").join("mcp.json"),
                ),
                (
                    McpFormat::Json,
                    "t3code",
                    proot.join(".t3").join("settings.json"),
                ),
                (
                    McpFormat::Json,
                    "cursor",
                    proot.join(".cursor").join("mcp.json"),
                ),
                (
                    McpFormat::Json,
                    "windsurf",
                    proot.join(".windsurf").join("mcp.json"),
                ),
                (
                    McpFormat::Json,
                    "kiro",
                    proot.join(".kiro").join("settings").join("mcp.json"),
                ),
                (
                    McpFormat::Json,
                    "zed",
                    proot.join(".config").join("zed").join("settings.json"),
                ),
                (
                    McpFormat::Json,
                    "cline-roo",
                    proot.join(".cline").join("mcp.json"),
                ),
                (
                    McpFormat::GooseYaml,
                    "goose",
                    proot.join(".goose").join("config.yaml"),
                ),
            ];
            for (fmt, h, p) in candidates {
                if p.is_file() {
                    proj_mcp_targets.push((path_mtime_nanos(&p), fmt, h, p));
                }
            }
        }
        mcp_targets.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.5.cmp(&b.5)));
        proj_mcp_targets.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.3.cmp(&b.3)));

        let mut process_mcp_file = |store: &mut EventStore,
                                    fmt: McpFormat,
                                    harness: &str,
                                    scope: &str,
                                    pid: &str,
                                    cfg_path: &Path|
         -> Result<(), StoreError> {
            let Ok(raw) = fs::read_to_string(cfg_path) else {
                return Ok(());
            };
            match fmt {
                McpFormat::Json => {
                    let Ok(Value::Object(root)) = serde_json::from_str::<Value>(&raw) else {
                        return Ok(());
                    };
                    let raw_mcp = root
                        .get("mcpServers")
                        .or_else(|| root.get("mcp"))
                        .or_else(|| root.get("context_servers"));
                    if let Some(Value::Object(mcp_map)) = raw_mcp {
                        // OpenCode stores servers at top-level `mcp.<name>` (also scan legacy nested `mcp.servers.<name>`).
                        if let Some(Value::Object(nested)) = mcp_map.get("servers") {
                            for (sname, spec) in nested {
                                if spec.is_object() {
                                    if let Ok((_, rc)) = store.upsert_mcp_server_raw(
                                        sname, scope, pid, harness, spec, now_ms,
                                    ) {
                                        mcp_cnt += 1;
                                        for (k, c) in rc {
                                            *redacted_counts.entry(k).or_insert(0) += c;
                                        }
                                    }
                                }
                            }
                        }
                        for (sname, spec) in mcp_map {
                            if sname == "servers" {
                                continue;
                            }
                            if spec.is_object() {
                                if let Ok((_, rc)) = store
                                    .upsert_mcp_server_raw(sname, scope, pid, harness, spec, now_ms)
                                {
                                    mcp_cnt += 1;
                                    for (k, c) in rc {
                                        *redacted_counts.entry(k).or_insert(0) += c;
                                    }
                                }
                            }
                        }
                    }
                    let raw_plugins = root.get("enabledPlugins").or_else(|| root.get("plugins"));
                    if let Some(Value::Object(pmap)) = raw_plugins {
                        for (pname, _pval) in pmap {
                            let plug_id = format!("{harness}:{scope}:{pname}");
                            let _ = store.register_plugin(
                                &plug_id,
                                pname,
                                "P2_hook",
                                harness,
                                harness,
                                scope,
                                BTreeMap::new(),
                                now_ms,
                            )?;
                            plugins_cnt += 1;
                        }
                    }
                }
                McpFormat::CodexToml => {
                    for (sname, spec) in parse_codex_toml_mcp_servers(&raw) {
                        if let Ok((_, rc)) =
                            store.upsert_mcp_server_raw(&sname, scope, pid, "codex", &spec, now_ms)
                        {
                            mcp_cnt += 1;
                            for (k, c) in rc {
                                *redacted_counts.entry(k).or_insert(0) += c;
                            }
                        }
                    }
                }
                McpFormat::GooseYaml => {
                    for (sname, spec) in parse_goose_yaml_mcp_servers(&raw) {
                        if let Ok((_, rc)) =
                            store.upsert_mcp_server_raw(&sname, scope, pid, "goose", &spec, now_ms)
                        {
                            mcp_cnt += 1;
                            for (k, c) in rc {
                                *redacted_counts.entry(k).or_insert(0) += c;
                            }
                        }
                    }
                }
            }
            Ok(())
        };

        for (_, fmt, harness, scope, pid, path) in mcp_targets {
            process_mcp_file(self, fmt, harness, scope, pid, &path)?;
        }
        for (_, fmt, harness, path) in proj_mcp_targets {
            process_mcp_file(self, fmt, harness, "project", project_id, &path)?;
        }

        // 2b. Scan on-disk Claude Code plugin bundles (`.claude/plugins/.../.claude-plugin/plugin.json`)
        // with automatic P1_declarative / P2_hook / P3_native_ext tier classification!
        let mut plugin_roots: Vec<(&str, PathBuf)> = Vec::new();
        if let Some(hroot) = home_root {
            plugin_roots.push(("user", hroot.join(".claude").join("plugins")));
        }
        if let Some(proot) = project_root {
            plugin_roots.push(("project", proot.join(".claude").join("plugins")));
        }
        for (pscope, proot) in plugin_roots {
            if !proot.is_dir() {
                continue;
            }
            // Also index Claude Code `installed_plugins.json` v2 registry entries!
            let installed_json = proot.join("installed_plugins.json");
            if installed_json.is_file() {
                if let Ok(raw_ip) = fs::read_to_string(&installed_json) {
                    if let Ok(val) = serde_json::from_str::<Value>(&raw_ip) {
                        if let Some(pmap) = val.get("plugins").and_then(Value::as_object) {
                            for (pname, entries) in pmap {
                                let mut meta = BTreeMap::new();
                                if let Some(first) = entries.as_array().and_then(|arr| arr.first())
                                {
                                    if let Some(ver) = first.get("version").and_then(Value::as_str)
                                    {
                                        meta.insert(
                                            "version".into(),
                                            Value::String(ver.to_string()),
                                        );
                                    }
                                    if let Some(ip) =
                                        first.get("installPath").and_then(Value::as_str)
                                    {
                                        meta.insert(
                                            "install_path".into(),
                                            Value::String(ip.to_string()),
                                        );
                                    }
                                }
                                let plug_id = format!("claude-code:{pscope}:{pname}");
                                if self
                                    .register_plugin(
                                        &plug_id,
                                        pname,
                                        "P2_hook",
                                        "claude-plugin",
                                        "claude-code",
                                        pscope,
                                        meta,
                                        now_ms,
                                    )
                                    .is_ok()
                                {
                                    plugins_cnt += 1;
                                }
                            }
                        }
                    }
                }
            }
            let mut stack = vec![(proot.clone(), 0usize)];
            while let Some((cur, depth)) = stack.pop() {
                if depth > 5 {
                    continue;
                }
                let manifest = cur.join(".claude-plugin").join("plugin.json");
                if manifest.is_file() {
                    if let Ok(raw_m) = fs::read_to_string(&manifest) {
                        if let Ok(mv) = serde_json::from_str::<Value>(&raw_m) {
                            let pname = mv
                                .get("name")
                                .and_then(Value::as_str)
                                .filter(|s| !s.trim().is_empty())
                                .map(ToString::to_string)
                                .unwrap_or_else(|| {
                                    cur.file_name()
                                        .and_then(|n| n.to_str())
                                        .unwrap_or("plugin")
                                        .to_string()
                                });
                            let has_native = cur.join("extension.json").is_file()
                                || cur.join("bin").is_dir()
                                || fs::read_dir(&cur).ok().into_iter().flatten().flatten().any(
                                    |e| {
                                        matches!(
                                            e.path().extension().and_then(|x| x.to_str()),
                                            Some("so" | "dylib" | "dll" | "wasm" | "node")
                                        )
                                    },
                                );
                            let has_hooks = cur.join("hooks").is_dir()
                                || cur.join("hooks.json").is_file()
                                || cur.join("scripts").is_dir();
                            let tier = if has_native {
                                "P3_native_ext"
                            } else if has_hooks {
                                "P2_hook"
                            } else {
                                "P1_declarative"
                            };
                            let mut meta = BTreeMap::new();
                            meta.insert(
                                "plugin_dir".into(),
                                Value::String(cur.to_string_lossy().into_owned()),
                            );
                            if let Some(ver) = mv.get("version").and_then(Value::as_str) {
                                meta.insert("version".into(), Value::String(ver.to_string()));
                            }
                            let plug_id = format!("claude-code:{pscope}:{pname}");
                            if self
                                .register_plugin(
                                    &plug_id,
                                    &pname,
                                    tier,
                                    "claude-plugin",
                                    "claude-code",
                                    pscope,
                                    meta,
                                    now_ms,
                                )
                                .is_ok()
                            {
                                plugins_cnt += 1;
                            }
                        }
                    }
                    continue;
                }
                if let Ok(rd) = fs::read_dir(&cur) {
                    for ent in rd.flatten() {
                        let p = ent.path();
                        if let Ok(m) = fs::symlink_metadata(&p) {
                            if m.is_dir() && !m.file_type().is_symlink() {
                                stack.push((p, depth + 1));
                            }
                        }
                    }
                }
            }
        }

        // 3. Scan Rules / Instructions (`CLAUDE.md` / `AGENTS.md` / `GEMINI.md` / `.cursorrules` / etc.) LWW by mtime!
        let rule_harnesses = [
            "claude-code",
            "codex",
            "antigravity",
            "gemini-cli",
            "opencode",
            "pi",
            "workbuddy",
            "t3code",
            "cursor",
            "windsurf",
            "cline-roo",
            "goose",
        ];
        let mut rule_candidates: Vec<(u128, &str, &str, &str, PathBuf)> = Vec::new();
        for harness in rule_harnesses {
            let Some((u_rel, p_rel)) = harness_rules_rel_paths(harness) else {
                continue;
            };
            if let Some(hroot) = home_root {
                let rp = hroot.join(u_rel);
                if rp.is_file() {
                    rule_candidates.push((path_mtime_nanos(&rp), harness, "user", "", rp));
                }
                if harness == "antigravity" {
                    for profile_dir in t3_embedded_antigravity_profile_dirs(hroot) {
                        let prp = profile_dir.join("GEMINI.md");
                        if prp.is_file() {
                            rule_candidates.push((
                                path_mtime_nanos(&prp),
                                "antigravity",
                                "user",
                                "",
                                prp,
                            ));
                        }
                    }
                }
            }
            if let Some(proot) = project_root {
                let rp = proot.join(p_rel);
                if rp.is_file() {
                    rule_candidates.push((
                        path_mtime_nanos(&rp),
                        harness,
                        "project",
                        project_id,
                        rp,
                    ));
                }
            }
        }
        rule_candidates.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.4.cmp(&b.4)));
        for (_, harness, scope, pid, rp) in rule_candidates {
            if let Ok(raw_md) = fs::read_to_string(&rp) {
                if !raw_md.trim().is_empty() {
                    if let Ok((_, rc)) =
                        self.upsert_rule_raw("primary", scope, pid, harness, &raw_md, now_ms)
                    {
                        rules_cnt += 1;
                        for (k, c) in rc {
                            *redacted_counts.entry(k).or_insert(0) += c;
                        }
                    }
                }
            }
        }

        Ok(ResourceScanReport {
            skills_registered: skills_cnt,
            mcp_servers_registered: mcp_cnt,
            plugins_registered: plugins_cnt,
            rules_registered: rules_cnt,
            redacted_secret_counts: redacted_counts,
            skipped_items: skipped,
        })
    }

    /// Register a workspace or user home directory for automatic background Skill, MCP & Rules live sync!
    #[allow(clippy::too_many_arguments)]
    pub fn register_resource_watch_root(
        &mut self,
        watch_id: &str,
        scope: &str,
        project_id: &str,
        base_root: &Path,
        canonical_skills_root: &Path,
        harnesses: &[String],
        auto_sync_skills: bool,
        auto_sync_mcp: bool,
        auto_sync_rules: bool,
        now_ms: i64,
    ) -> Result<ResourceWatchRoot, StoreError> {
        let base_str = base_root.to_string_lossy().into_owned();
        let canon_str = canonical_skills_root.to_string_lossy().into_owned();
        let h_json = serde_json::to_string(harnesses).unwrap_or_else(|_| "[]".into());
        self.conn.execute(
            "INSERT INTO resource_watch_roots(
                watch_id, scope, project_id, base_root, canonical_skills_root,
                harnesses_json, auto_sync_skills, auto_sync_mcp, auto_sync_rules, updated_at_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
             ON CONFLICT(watch_id) DO UPDATE SET
                scope = excluded.scope,
                project_id = excluded.project_id,
                base_root = excluded.base_root,
                canonical_skills_root = excluded.canonical_skills_root,
                harnesses_json = excluded.harnesses_json,
                auto_sync_skills = excluded.auto_sync_skills,
                auto_sync_mcp = excluded.auto_sync_mcp,
                auto_sync_rules = excluded.auto_sync_rules,
                updated_at_ms = excluded.updated_at_ms",
            params![
                watch_id,
                scope,
                project_id,
                base_str,
                canon_str,
                h_json,
                if auto_sync_skills { 1 } else { 0 },
                if auto_sync_mcp { 1 } else { 0 },
                if auto_sync_rules { 1 } else { 0 },
                now_ms
            ],
        )?;
        Ok(ResourceWatchRoot {
            watch_id: watch_id.into(),
            scope: scope.into(),
            project_id: project_id.into(),
            base_root: base_str,
            canonical_skills_root: canon_str,
            harnesses: harnesses.to_vec(),
            auto_sync_skills,
            auto_sync_mcp,
            auto_sync_rules,
            updated_at_ms: now_ms,
        })
    }

    pub fn list_resource_watch_roots(&self) -> Result<Vec<ResourceWatchRoot>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT watch_id, scope, project_id, base_root, canonical_skills_root,
                    harnesses_json, auto_sync_skills, auto_sync_mcp, auto_sync_rules, updated_at_ms
             FROM resource_watch_roots ORDER BY watch_id ASC",
        )?;
        let rows = stmt.query_map([], |r| {
            let hjson: String = r.get(5)?;
            let sk: i64 = r.get(6)?;
            let mc: i64 = r.get(7)?;
            let ru: i64 = r.get(8)?;
            Ok(ResourceWatchRoot {
                watch_id: r.get(0)?,
                scope: r.get(1)?,
                project_id: r.get(2)?,
                base_root: r.get(3)?,
                canonical_skills_root: r.get(4)?,
                harnesses: serde_json::from_str(&hjson).unwrap_or_default(),
                auto_sync_skills: sk != 0,
                auto_sync_mcp: mc != 0,
                auto_sync_rules: ru != 0,
                updated_at_ms: r.get(9)?,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn unregister_resource_watch_root(&mut self, watch_id: &str) -> Result<usize, StoreError> {
        let n = self.conn.execute(
            "DELETE FROM resource_watch_roots WHERE watch_id = ?1",
            [watch_id],
        )?;
        Ok(n)
    }
}

fn is_nms_hook_command(cmd: &str) -> bool {
    cmd.contains("nms-hook")
        || cmd.contains("nexus-memory-system-hook")
        || cmd.contains("nexus-hook")
}

fn is_nexus_hook_entry(val: &Value) -> bool {
    if let Some(cmd) = val.get("command").and_then(Value::as_str) {
        if is_nms_hook_command(cmd) {
            return true;
        }
    }
    if let Some(arr) = val.get("hooks").and_then(Value::as_array) {
        return arr.iter().any(|h| {
            h.get("command")
                .and_then(Value::as_str)
                .map(is_nms_hook_command)
                .unwrap_or(false)
        });
    }
    false
}

fn strip_managed_block(existing: &str, begin_marker: &str, end_marker: &str) -> String {
    if let (Some(b), Some(e)) = (existing.find(begin_marker), existing.find(end_marker)) {
        if e >= b {
            let after_end = &existing[e + end_marker.len()..];
            let after_clean = after_end.strip_prefix('\n').unwrap_or(after_end);
            let before_clean = existing[..b].trim_end_matches('\n');
            if before_clean.is_empty() {
                return after_clean.to_string();
            }
            if after_clean.is_empty() {
                return format!("{before_clean}\n");
            }
            return format!("{before_clean}\n{after_clean}");
        }
    }
    existing.to_string()
}

fn normalize_harness_mcp_family(harness: &str) -> &str {
    match harness {
        "codex" | "codex-cli" | "codex-app" => "codex",
        other => other,
    }
}

fn normalize_mcp_plugin_key(raw: &str) -> String {
    let base = raw.split('@').next().unwrap_or(raw).trim();
    base.to_ascii_lowercase().replace('-', "_")
}

/// Layer-2 emit guard: rejects invalid transport rows (`command == None && url == None`)
/// AND blocks cross-harness broadcast of harness-private relative-path commands (`./...`, `../...`)
/// or per-agent Magpie Hub URLs (`/mcp/magpie/hub/<agent>`).
fn is_syncable_mcp_server_for_target(srv: &McpRegistryEntry, target_harness: &str) -> bool {
    let cmd = srv
        .command
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let url = srv.url.as_deref().map(str::trim).filter(|s| !s.is_empty());
    if cmd.is_none() && url.is_none() {
        return false;
    }
    let same_family = normalize_harness_mcp_family(&srv.source_harness)
        == normalize_harness_mcp_family(target_harness);
    if !same_family {
        if let Some(c) = cmd {
            if c.starts_with("./")
                || c.starts_with("../")
                || c.starts_with(".\\")
                || c.starts_with("..\\")
            {
                return false;
            }
        }
        if let Some(u) = url {
            if u.to_ascii_lowercase().contains("/mcp/magpie/hub/") {
                return false;
            }
        }
    }
    true
}

fn collect_existing_toml_mcp_servers(toml_text: &str) -> std::collections::HashSet<String> {
    let mut names = std::collections::HashSet::new();
    for raw_line in toml_text.lines() {
        let t = strip_toml_line_comment(raw_line).trim();
        if t.starts_with("[[") || !t.starts_with('[') || !t.ends_with(']') {
            continue;
        }
        let sec = t[1..t.len() - 1].trim();
        let segs = split_toml_table_segments(sec);
        if segs.len() >= 2 && segs[0] == "mcp_servers" && !segs[1].is_empty() {
            names.insert(segs[1].to_ascii_lowercase());
        }
    }
    names
}

/// Collect normalized names of enabled native Codex `[plugins."<name>@..."]` tables so
/// `sync_mcp_to_harness_config` never injects a duplicate `[mcp_servers.<name>]` for an MCP
/// already provided by an enabled Codex plugin (e.g. `real-world-interaction@personal`).
fn collect_enabled_codex_plugins(toml_text: &str) -> std::collections::HashSet<String> {
    let mut enabled = std::collections::HashSet::new();
    let mut active_plugin: Option<(String, bool)> = None;

    for raw_line in toml_text.lines() {
        let line = strip_toml_line_comment(raw_line).trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with("[[") && line.ends_with("]]") {
            if let Some((name, true)) = active_plugin.take() {
                enabled.insert(name);
            }
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            if let Some((name, true)) = active_plugin.take() {
                enabled.insert(name);
            }
            let sec = line[1..line.len() - 1].trim();
            let segs = split_toml_table_segments(sec);
            if segs.len() == 2 && segs[0] == "plugins" && !segs[1].is_empty() {
                active_plugin = Some((normalize_mcp_plugin_key(&segs[1]), true));
            }
            continue;
        }
        if let Some((_, ref mut is_enabled)) = active_plugin {
            if let Some((k_raw, v_raw)) = line.split_once('=') {
                if parse_toml_string_literal(k_raw.trim()) == "enabled"
                    && v_raw.trim().eq_ignore_ascii_case("false")
                {
                    *is_enabled = false;
                }
            }
        }
    }
    if let Some((name, true)) = active_plugin {
        enabled.insert(name);
    }
    enabled
}
