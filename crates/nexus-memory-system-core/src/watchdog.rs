//! Automatic Runtime Health Watchdog & Strictly Redacted GitHub Issues Feedback Engine.
//!
//! Designed for PUBLIC repositories (`DestroyedTeam/NexusMemory`):
//! - **Allowlist-only telemetry**: NEVER emits conversation text, prompts, session titles,
//!   local paths, OS usernames, hostnames, or API keys/tokens.
//! - **Double-layer redaction**: runs `resources::redact_text` plus linear scrubbing of
//!   `$HOME`, `$USER`, `/Users/<seg>`, `/home/<seg>`, `C:\Users\<seg>`, and email addresses.
//! - **Strict deduplication & cooldown**: version-independent 16-hex SHA-256 fingerprint per
//!   `(kind, harness_id, error_category)` so patch upgrades never spam duplicate issues, local
//!   cooldown gate (default 24h), and pre-flight `gh issue list --search` check against both the
//!   fingerprint tag and canonical root-cause title prefix.
//! - **Zero IPC stall**: background daemon auto-reporting dispatches on a detached worker
//!   thread and drains results back into `coordinator_meta` on heartbeat.

use crate::adapters::sha256_hex;
use crate::resources::redact_text;
use crate::runtime_guards::{GuiProcessProbe, OsGuiProcessProbe};
use crate::store::{EventStore, StoreError};
use crate::time_util::epoch_ms_to_rfc3339;
use crate::watcher::WatchTickReport;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::Instant;

pub const WATCHDOG_CONFIG_META_KEY: &str = "watchdog_feedback_config_v1";
pub const WATCHDOG_INCIDENTS_META_KEY: &str = "watchdog_incidents_v1";
pub const WATCHDOG_LAST_ERR_META_KEY: &str = "watchdog_last_report_error_v1";
pub const DEFAULT_FEEDBACK_REPO: &str = "DestroyedTeam/NexusMemory";
const MAX_STORED_INCIDENTS: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WatchdogFeedbackConfig {
    #[serde(default = "default_repo")]
    pub repo: String,
    #[serde(default)]
    pub auto_report_enabled: bool,
    #[serde(default = "default_cooldown_secs")]
    pub cooldown_secs: u64,
    #[serde(default = "default_deferred_stuck_hours")]
    pub deferred_stuck_hours: u64,
    #[serde(default = "default_high_rss_mib")]
    pub high_rss_mib: u64,
    #[serde(default = "default_high_cpu_pct")]
    pub high_cpu_pct: u64,
    #[serde(default = "default_high_tick_ms")]
    pub high_tick_ms: u64,
}

fn default_repo() -> String {
    DEFAULT_FEEDBACK_REPO.to_string()
}
fn default_cooldown_secs() -> u64 {
    86_400
}
fn default_deferred_stuck_hours() -> u64 {
    2
}
fn default_high_rss_mib() -> u64 {
    512
}
fn default_high_cpu_pct() -> u64 {
    50
}
fn default_high_tick_ms() -> u64 {
    5_000
}

impl Default for WatchdogFeedbackConfig {
    fn default() -> Self {
        Self {
            repo: default_repo(),
            auto_report_enabled: false,
            cooldown_secs: default_cooldown_secs(),
            deferred_stuck_hours: default_deferred_stuck_hours(),
            high_rss_mib: default_high_rss_mib(),
            high_cpu_pct: default_high_cpu_pct(),
            high_tick_ms: default_high_tick_ms(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WatchdogIncident {
    pub fingerprint: String,
    pub kind: String,
    pub severity: String,
    pub harness_id: String,
    pub error_category: String,
    pub summary: String,
    #[serde(default)]
    pub metrics: BTreeMap<String, i64>,
    pub occurrences: u64,
    pub first_seen_ms: i64,
    pub last_seen_ms: i64,
    #[serde(default)]
    pub last_reported_at_ms: Option<i64>,
    #[serde(default)]
    pub issue_url: Option<String>,
    #[serde(default)]
    pub resolved_at_ms: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WatchdogStatusSnapshot {
    pub config: WatchdogFeedbackConfig,
    pub incidents: Vec<WatchdogIncident>,
    pub active_anomaly_count: usize,
    pub gh_cli_available: bool,
    pub last_report_error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WatchdogReportOutcome {
    pub dry_run: bool,
    pub reported: bool,
    pub deduplicated_existing: bool,
    pub repo: String,
    pub fingerprint: String,
    pub title: String,
    pub body: String,
    pub issue_url: Option<String>,
    pub error: Option<String>,
}

/// Validate GitHub `<owner>/<name>` repository slug strictly.
pub fn is_valid_github_repo(repo: &str) -> bool {
    let trimmed = repo.trim();
    let Some((owner, name)) = trimmed.split_once('/') else {
        return false;
    };
    if owner.is_empty() || name.is_empty() || name.contains('/') {
        return false;
    }
    let ok_seg = |s: &str| {
        s.len() <= 100
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
            && !s.starts_with('.')
            && !s.starts_with('-')
            && !s.ends_with('.')
    };
    ok_seg(owner) && ok_seg(name)
}

/// Restrict harness names in public telemetry strictly to known static harness slugs.
pub fn allowlisted_harness_slug(raw: &str) -> String {
    let norm = raw.trim().to_ascii_lowercase();
    match norm.as_str() {
        "claude-code"
        | "claude-desktop"
        | "claude-desktop-3p-chat"
        | "claude-desktop-3p-cowork"
        | "claude-desktop-3p-code"
        | "codex"
        | "codex-cli"
        | "codex-app"
        | "antigravity"
        | "antigravity-acp"
        | "gemini-cli"
        | "t3code"
        | "t3-code"
        | "cursor"
        | "windsurf"
        | "opencode"
        | "pi"
        | "workbuddy"
        | "kiro"
        | "goose"
        | "aider"
        | "continue"
        | "zed"
        | "cline"
        | "roo"
        | "dsh"
        | "amp"
        | "trae"
        | "warp-oz"
        | "chatgpt"
        | "daemon"
        | "control-center" => norm,
        _ => "unknown".to_string(),
    }
}

/// Map any `StoreError` to a strictly non-PII static error category tag (never leaks paths or text).
pub fn classify_store_error(err: &StoreError) -> &'static str {
    match err {
        StoreError::Sql(se) => {
            let msg = se.to_string().to_ascii_lowercase();
            if msg.contains("locked") || msg.contains("busy") {
                "sqlite_busy_or_locked"
            } else if msg.contains("corrupt")
                || msg.contains("not a database")
                || msg.contains("malformed")
            {
                "sqlite_corrupt_or_invalid"
            } else if msg.contains("readonly") || msg.contains("read-only") {
                "sqlite_readonly"
            } else if msg.contains("no such table") || msg.contains("no such column") {
                "sqlite_schema_mismatch"
            } else {
                "sqlite_error"
            }
        }
        StoreError::Io(ioe) => match ioe.kind() {
            std::io::ErrorKind::NotFound => "io_not_found",
            std::io::ErrorKind::PermissionDenied => "io_permission_denied",
            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut => "io_timeout",
            std::io::ErrorKind::InvalidData => "io_invalid_data",
            _ => "io_error",
        },
        StoreError::Protocol(_) => "protocol_error",
        StoreError::FencedOut(_) => "lock_fencing_error",
        StoreError::Conflict(_) => "conflict_error",
        StoreError::NotFound(_) => "not_found_error",
        StoreError::State(s) => {
            let low = s.to_ascii_lowercase();
            if low.contains("schema") {
                "schema_guard_error"
            } else if low.contains("lock") || low.contains("fencing") {
                "lock_fencing_error"
            } else if low.contains("json") || low.contains("utf") || low.contains("protobuf") {
                "decode_error"
            } else {
                "state_error"
            }
        }
    }
}

/// Double-layer public-repo scrubber: strips secrets (`redact_text`), `$HOME`/`$USER` env values,
/// Unix/Windows user home path prefixes, and email addresses.
pub fn sanitize_public_text(input: &str) -> String {
    let (mut s, _) = redact_text(input);
    for env_key in ["HOME", "USERPROFILE"] {
        if let Ok(val) = std::env::var(env_key) {
            let t = val.trim();
            if t.len() >= 4 {
                s = s.replace(t, "<HOME>");
            }
        }
    }
    for env_key in ["USER", "USERNAME", "LOGNAME"] {
        if let Ok(val) = std::env::var(env_key) {
            let t = val.trim();
            if t.len() >= 3 {
                s = s.replace(t, "<USER>");
            }
        }
    }
    // Scrub `/Users/<seg>` and `/home/<seg>` paths linearly
    for prefix in ["/Users/", "/home/", "C:\\Users\\", "c:\\Users\\"] {
        while let Some(idx) = s.find(prefix) {
            let after = idx + prefix.len();
            let rest = &s[after..];
            let seg_len = rest
                .find(['/', '\\', ' ', '\t', '\n', '"', '\'', ')', ']'])
                .unwrap_or(rest.len());
            let mut next = String::with_capacity(s.len());
            next.push_str(&s[..idx]);
            next.push_str("<HOME>");
            next.push_str(&s[after + seg_len..]);
            s = next;
        }
    }
    // Scrub simple `local@domain.tld` email tokens
    let mut cleaned_tokens = Vec::new();
    for tok in s.split(' ') {
        if let Some((local, dom)) = tok.split_once('@') {
            if !local.is_empty()
                && !dom.is_empty()
                && dom.contains('.')
                && !tok.starts_with("http://")
                && !tok.starts_with("https://")
            {
                cleaned_tokens.push("<REDACTED_EMAIL>".to_string());
                continue;
            }
        }
        cleaned_tokens.push(tok.to_string());
    }
    let out = cleaned_tokens.join(" ");
    out.chars().take(1200).collect()
}

/// Compute a deterministic, **version-independent** 16-hex fingerprint for an anomaly root cause
/// `(kind, harness_id, error_category)`. `_app_version` is intentionally excluded so patch upgrades
/// never file duplicate GitHub issues for the same ongoing root cause (the live app version is
/// still recorded in the issue Markdown body).
pub fn compute_incident_fingerprint(
    kind: &str,
    harness_id: &str,
    error_category: &str,
    _app_version: &str,
) -> String {
    let raw = format!(
        "nms-wd-v2|{}|{}|{}",
        kind.trim(),
        allowlisted_harness_slug(harness_id),
        error_category.trim()
    );
    sha256_hex(raw.as_bytes())[..16].to_string()
}

/// Resolve `gh` CLI executable from `PATH` or standard macOS/Linux/Homebrew locations
/// (needed when `nmsd` is launched inside a macOS `.app` bundle where LaunchServices
/// strips `/opt/homebrew/bin` and `/usr/local/bin` from `PATH`).
pub fn resolve_gh_cli_path() -> Option<std::path::PathBuf> {
    let bin_name = if cfg!(windows) { "gh.exe" } else { "gh" };
    if let Some(paths) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&paths) {
            let cand = dir.join(bin_name);
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    #[cfg(not(windows))]
    {
        for dir in ["/opt/homebrew/bin", "/usr/local/bin", "/usr/bin"] {
            let cand = Path::new(dir).join(bin_name);
            if cand.is_file() {
                return Some(cand);
            }
        }
        if let Some(home) = std::env::var_os("HOME") {
            let cand = std::path::PathBuf::from(home)
                .join(".local/bin")
                .join(bin_name);
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    None
}

pub fn is_gh_cli_available() -> bool {
    resolve_gh_cli_path().is_some()
}

pub fn build_redacted_issue_markdown(
    incident: &WatchdogIncident,
    user_note: Option<&str>,
) -> (String, String) {
    let fp = &incident.fingerprint;
    let title = format!(
        "[Watchdog] {} ({}/{}) [{}]",
        incident.kind, incident.harness_id, incident.error_category, fp
    );
    let first_iso =
        epoch_ms_to_rfc3339(incident.first_seen_ms).unwrap_or_else(|_| "unknown".into());
    let last_iso = epoch_ms_to_rfc3339(incident.last_seen_ms).unwrap_or_else(|_| "unknown".into());

    let mut body = String::new();
    body.push_str(&format!("<!-- nms-watchdog-fp:{fp} -->\n"));
    body.push_str("## Automated Health Watchdog Feedback (Redacted)\n\n");
    body.push_str(
        "> Strictly redacted diagnostics from Nexus Memory System. Contains zero conversation text, zero prompts, zero secrets, and zero local user paths.\n\n",
    );
    body.push_str("| Field | Value |\n|---|---|\n");
    body.push_str(&format!("| Fingerprint | `[nms-fp:{fp}]` |\n"));
    body.push_str(&format!("| Kind | `{}` |\n", incident.kind));
    body.push_str(&format!("| Severity | `{}` |\n", incident.severity));
    body.push_str(&format!("| Harness | `{}` |\n", incident.harness_id));
    body.push_str(&format!("| Category | `{}` |\n", incident.error_category));
    body.push_str(&format!(
        "| Version | `v{}` (`{}` / `{}`) |\n",
        env!("CARGO_PKG_VERSION"),
        std::env::consts::OS,
        std::env::consts::ARCH
    ));
    body.push_str(&format!("| Occurrences | `{}` |\n", incident.occurrences));
    body.push_str(&format!("| First Seen | `{first_iso}` |\n"));
    body.push_str(&format!("| Last Seen | `{last_iso}` |\n"));

    body.push_str("\n### Summary\n\n");
    body.push_str(&sanitize_public_text(&incident.summary));
    body.push('\n');

    if !incident.metrics.is_empty() {
        body.push_str("\n### Numeric Telemetry\n\n```json\n");
        if let Ok(pretty) = serde_json::to_string_pretty(&incident.metrics) {
            body.push_str(&pretty);
        }
        body.push_str("\n```\n");
    }

    if let Some(note) = user_note.map(str::trim).filter(|s| !s.is_empty()) {
        body.push_str("\n### User Note (Sanitized)\n\n");
        body.push_str(&sanitize_public_text(note));
        body.push('\n');
    }

    body.push_str("\n### Triage Checklist\n");
    body.push_str("- [ ] Verify whether reproducible on latest `main`\n");
    body.push_str("- [ ] Confirm root cause vs transient environment condition\n");
    body.push_str("- [ ] Patch + add regression test or close with verified root-cause note\n");

    (sanitize_public_text(&title), body)
}

fn query_open_issue_url(gh_bin: &Path, repo: &str, search_query: &str) -> Option<String> {
    let out = Command::new(gh_bin)
        .args([
            "issue",
            "list",
            "--repo",
            repo,
            "--state",
            "open",
            "--search",
            search_query,
            "--json",
            "url",
            "--limit",
            "1",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let val: serde_json::Value = serde_json::from_slice(&out.stdout).ok()?;
    val.as_array()?
        .first()?
        .get("url")?
        .as_str()
        .map(ToString::to_string)
}

fn find_existing_open_issue_url(repo: &str, incident: &WatchdogIncident) -> Option<String> {
    let gh_bin = resolve_gh_cli_path()?;
    // 1. Exact fingerprint tag match (v2 or legacy v1)
    let fp_query = format!("\"[nms-fp:{}]\" in:body,title", incident.fingerprint);
    if let Some(url) = query_open_issue_url(&gh_bin, repo, &fp_query) {
        return Some(url);
    }
    // 2. Canonical root-cause title prefix match so an already-open issue from an older
    //    fingerprint format is NEVER duplicated across upgrades.
    let root_cause_prefix = format!(
        "[Watchdog] {} ({}/{})",
        incident.kind, incident.harness_id, incident.error_category
    );
    let title_query = format!("\"{root_cause_prefix}\" in:title");
    query_open_issue_url(&gh_bin, repo, &title_query)
}

/// Submit a strictly redacted issue via `gh issue create` (deduplicating against open issues first).
pub fn submit_github_issue_via_gh(
    repo: &str,
    incident: &WatchdogIncident,
    user_note: Option<&str>,
) -> WatchdogReportOutcome {
    let (title, body) = build_redacted_issue_markdown(incident, user_note);
    if !is_valid_github_repo(repo) {
        return WatchdogReportOutcome {
            dry_run: false,
            reported: false,
            deduplicated_existing: false,
            repo: repo.to_string(),
            fingerprint: incident.fingerprint.clone(),
            title,
            body,
            issue_url: None,
            error: Some("invalid GitHub repository slug (expected owner/name)".into()),
        };
    }

    if let Some(existing_url) = find_existing_open_issue_url(repo, incident) {
        return WatchdogReportOutcome {
            dry_run: false,
            reported: true,
            deduplicated_existing: true,
            repo: repo.to_string(),
            fingerprint: incident.fingerprint.clone(),
            title,
            body,
            issue_url: Some(existing_url),
            error: None,
        };
    }

    let Some(gh_bin) = resolve_gh_cli_path() else {
        return WatchdogReportOutcome {
            dry_run: false,
            reported: false,
            deduplicated_existing: false,
            repo: repo.to_string(),
            fingerprint: incident.fingerprint.clone(),
            title,
            body,
            issue_url: None,
            error: Some("gh CLI not found in PATH or standard install directories".into()),
        };
    };

    // Try with `auto-feedback` label first; if repo lacks label, retry without `--label`.
    let run_create = |with_label: bool| {
        let mut cmd = Command::new(&gh_bin);
        cmd.args([
            "issue", "create", "--repo", repo, "--title", &title, "--body", &body,
        ]);
        if with_label {
            cmd.args(["--label", "auto-feedback"]);
        }
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
    };

    let output = match run_create(true) {
        Ok(out) if out.status.success() => Ok(out),
        Ok(out) => {
            let err_s = String::from_utf8_lossy(&out.stderr);
            if err_s.to_ascii_lowercase().contains("label") {
                run_create(false)
            } else {
                Ok(out)
            }
        }
        Err(e) => Err(e),
    };

    match output {
        Ok(out) if out.status.success() => {
            let url = String::from_utf8_lossy(&out.stdout)
                .lines()
                .rev()
                .find(|l| l.trim().starts_with("http"))
                .map(|l| l.trim().to_string());
            WatchdogReportOutcome {
                dry_run: false,
                reported: true,
                deduplicated_existing: false,
                repo: repo.to_string(),
                fingerprint: incident.fingerprint.clone(),
                title,
                body,
                issue_url: url,
                error: None,
            }
        }
        Ok(out) => {
            let stderr = sanitize_public_text(&String::from_utf8_lossy(&out.stderr));
            WatchdogReportOutcome {
                dry_run: false,
                reported: false,
                deduplicated_existing: false,
                repo: repo.to_string(),
                fingerprint: incident.fingerprint.clone(),
                title,
                body,
                issue_url: None,
                error: Some(if stderr.trim().is_empty() {
                    format!("gh issue create exited with status {}", out.status)
                } else {
                    stderr
                }),
            }
        }
        Err(e) => WatchdogReportOutcome {
            dry_run: false,
            reported: false,
            deduplicated_existing: false,
            repo: repo.to_string(),
            fingerprint: incident.fingerprint.clone(),
            title,
            body,
            issue_url: None,
            error: Some(format!("failed to invoke gh CLI: {}", e.kind())),
        },
    }
}

impl EventStore {
    pub fn load_watchdog_config(&self) -> WatchdogFeedbackConfig {
        self.get_coordinator_meta_text(WATCHDOG_CONFIG_META_KEY)
            .ok()
            .flatten()
            .and_then(|raw| serde_json::from_str::<WatchdogFeedbackConfig>(&raw).ok())
            .unwrap_or_default()
    }

    pub fn save_watchdog_config(
        &mut self,
        cfg: &WatchdogFeedbackConfig,
    ) -> Result<WatchdogFeedbackConfig, StoreError> {
        if !is_valid_github_repo(&cfg.repo) {
            return Err(StoreError::State(
                "invalid feedback repository format (expected owner/name)".into(),
            ));
        }
        let mut normalized = cfg.clone();
        normalized.repo = normalized.repo.trim().to_string();
        normalized.cooldown_secs = normalized.cooldown_secs.clamp(300, 30 * 86_400);
        normalized.deferred_stuck_hours = normalized.deferred_stuck_hours.clamp(1, 168);
        normalized.high_rss_mib = normalized.high_rss_mib.clamp(128, 16_384);
        normalized.high_cpu_pct = normalized.high_cpu_pct.clamp(10, 400);
        normalized.high_tick_ms = normalized.high_tick_ms.clamp(500, 120_000);

        let raw =
            serde_json::to_string(&normalized).map_err(|e| StoreError::State(e.to_string()))?;
        self.set_coordinator_meta_text(WATCHDOG_CONFIG_META_KEY, &raw)?;
        Ok(normalized)
    }

    pub fn load_watchdog_incidents(&self) -> Vec<WatchdogIncident> {
        self.get_coordinator_meta_text(WATCHDOG_INCIDENTS_META_KEY)
            .ok()
            .flatten()
            .and_then(|raw| serde_json::from_str::<Vec<WatchdogIncident>>(&raw).ok())
            .unwrap_or_default()
    }

    fn save_watchdog_incidents(
        &mut self,
        incidents: &[WatchdogIncident],
    ) -> Result<(), StoreError> {
        let mut bounded: Vec<WatchdogIncident> = incidents.to_vec();
        bounded.sort_by(|a, b| {
            a.resolved_at_ms
                .is_some()
                .cmp(&b.resolved_at_ms.is_some())
                .then_with(|| b.last_seen_ms.cmp(&a.last_seen_ms))
        });
        bounded.truncate(MAX_STORED_INCIDENTS);
        let raw = serde_json::to_string(&bounded).map_err(|e| StoreError::State(e.to_string()))?;
        self.set_coordinator_meta_text(WATCHDOG_INCIDENTS_META_KEY, &raw)?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn record_watchdog_incident(
        &mut self,
        kind: &str,
        severity: &str,
        harness_id: &str,
        error_category: &str,
        summary: &str,
        metrics: BTreeMap<String, i64>,
        now_ms: i64,
    ) -> Result<WatchdogIncident, StoreError> {
        let h_slug = allowlisted_harness_slug(harness_id);
        let fp =
            compute_incident_fingerprint(kind, &h_slug, error_category, env!("CARGO_PKG_VERSION"));
        let clean_summary = sanitize_public_text(summary);
        let mut list = self.load_watchdog_incidents();

        // Collapse any legacy versioned duplicates sharing the exact `(kind, harness_id, error_category)`
        // root cause so upgrades preserve cooldowns and issue URLs instead of leaving stale rows.
        let mut matching_indices: Vec<usize> = list
            .iter()
            .enumerate()
            .filter(|(_, i)| {
                i.fingerprint == fp
                    || (i.resolved_at_ms.is_none()
                        && i.kind == kind
                        && i.harness_id == h_slug
                        && i.error_category == error_category)
            })
            .map(|(idx, _)| idx)
            .collect();

        let updated = if let Some(primary_idx) = matching_indices.first().copied() {
            let mut merged_first_seen = list[primary_idx].first_seen_ms;
            let mut merged_last_reported = list[primary_idx].last_reported_at_ms;
            let mut merged_issue_url = list[primary_idx].issue_url.clone();
            let mut merged_occurrences = list[primary_idx].occurrences;

            for &dup_idx in matching_indices.iter().skip(1) {
                let dup = &list[dup_idx];
                merged_first_seen = merged_first_seen.min(dup.first_seen_ms);
                merged_occurrences = merged_occurrences.saturating_add(dup.occurrences);
                if dup.last_reported_at_ms > merged_last_reported {
                    merged_last_reported = dup.last_reported_at_ms;
                    if dup.issue_url.is_some() {
                        merged_issue_url = dup.issue_url.clone();
                    }
                } else if merged_issue_url.is_none() && dup.issue_url.is_some() {
                    merged_issue_url = dup.issue_url.clone();
                }
            }

            // Remove secondary duplicates in reverse index order before updating primary
            matching_indices.sort_unstable();
            for dup_idx in matching_indices.into_iter().skip(1).rev() {
                list.remove(dup_idx);
            }

            let existing = &mut list[primary_idx];
            existing.fingerprint = fp;
            existing.severity = severity.to_string();
            existing.summary = clean_summary;
            existing.metrics = metrics;
            existing.occurrences = merged_occurrences.saturating_add(1);
            existing.first_seen_ms = merged_first_seen;
            existing.last_seen_ms = now_ms;
            existing.last_reported_at_ms = merged_last_reported;
            existing.issue_url = merged_issue_url;
            existing.resolved_at_ms = None;
            existing.clone()
        } else {
            let inc = WatchdogIncident {
                fingerprint: fp,
                kind: kind.to_string(),
                severity: severity.to_string(),
                harness_id: h_slug,
                error_category: error_category.to_string(),
                summary: clean_summary,
                metrics,
                occurrences: 1,
                first_seen_ms: now_ms,
                last_seen_ms: now_ms,
                last_reported_at_ms: None,
                issue_url: None,
                resolved_at_ms: None,
            };
            list.push(inc.clone());
            inc
        };

        self.save_watchdog_incidents(&list)?;
        Ok(updated)
    }

    pub fn mark_watchdog_incident_reported(
        &mut self,
        fingerprint: &str,
        issue_url: Option<&str>,
        now_ms: i64,
        err: Option<&str>,
    ) -> Result<(), StoreError> {
        if let Some(e) = err {
            let _ = self
                .set_coordinator_meta_text(WATCHDOG_LAST_ERR_META_KEY, &sanitize_public_text(e));
            return Ok(());
        }
        let _ = self.set_coordinator_meta_text(WATCHDOG_LAST_ERR_META_KEY, "");
        let mut list = self.load_watchdog_incidents();
        if let Some(item) = list.iter_mut().find(|i| i.fingerprint == fingerprint) {
            item.last_reported_at_ms = Some(now_ms);
            if let Some(u) = issue_url {
                item.issue_url = Some(u.to_string());
            }
            self.save_watchdog_incidents(&list)?;
        }
        Ok(())
    }

    pub fn resolve_watchdog_incident(
        &mut self,
        fingerprint: &str,
        now_ms: i64,
    ) -> Result<bool, StoreError> {
        let mut list = self.load_watchdog_incidents();
        let mut changed = false;
        for item in &mut list {
            if item.fingerprint == fingerprint && item.resolved_at_ms.is_none() {
                item.resolved_at_ms = Some(now_ms);
                changed = true;
            }
        }
        if changed {
            self.save_watchdog_incidents(&list)?;
        }
        Ok(changed)
    }

    pub fn resolve_watchdog_incidents_by_kind(
        &mut self,
        kind: &str,
        now_ms: i64,
    ) -> Result<usize, StoreError> {
        let mut list = self.load_watchdog_incidents();
        let mut count = 0usize;
        for item in &mut list {
            if item.kind == kind && item.resolved_at_ms.is_none() {
                item.resolved_at_ms = Some(now_ms);
                count += 1;
            }
        }
        if count > 0 {
            self.save_watchdog_incidents(&list)?;
        }
        Ok(count)
    }

    pub fn watchdog_status(&self) -> WatchdogStatusSnapshot {
        let config = self.load_watchdog_config();
        let incidents = self.load_watchdog_incidents();
        let active_anomaly_count = incidents
            .iter()
            .filter(|i| i.resolved_at_ms.is_none())
            .count();
        let last_report_error = self
            .get_coordinator_meta_text(WATCHDOG_LAST_ERR_META_KEY)
            .ok()
            .flatten()
            .filter(|s| !s.trim().is_empty());
        WatchdogStatusSnapshot {
            config,
            incidents,
            active_anomaly_count,
            gh_cli_available: is_gh_cli_available(),
            last_report_error,
        }
    }

    /// Preview (`dry_run: true`) or submit (`dry_run: false`) a redacted GitHub Issue for either
    /// a specific incident `fingerprint`, the newest active incident, or a manual health snapshot.
    pub fn render_or_submit_feedback_report(
        &mut self,
        fingerprint: Option<&str>,
        user_note: Option<&str>,
        dry_run: bool,
        now_ms: i64,
    ) -> Result<WatchdogReportOutcome, StoreError> {
        let cfg = self.load_watchdog_config();
        let incidents = self.load_watchdog_incidents();

        let target = if let Some(fp) = fingerprint.map(str::trim).filter(|s| !s.is_empty()) {
            incidents
                .into_iter()
                .find(|i| i.fingerprint == fp)
                .ok_or_else(|| StoreError::State(format!("unknown watchdog fingerprint: {fp}")))?
        } else if let Some(active) = incidents.into_iter().find(|i| i.resolved_at_ms.is_none()) {
            active
        } else {
            let doc = self.doctor_report()?;
            let mut metrics = BTreeMap::new();
            metrics.insert("session_count".into(), doc.session_count as i64);
            metrics.insert("event_count".into(), doc.event_count as i64);
            metrics.insert("binding_count".into(), doc.binding_count as i64);
            metrics.insert("active_lock_count".into(), doc.active_lock_count as i64);
            metrics.insert(
                "quarantined_conflict_count".into(),
                doc.quarantined_conflict_count as i64,
            );
            metrics.insert("rss_kib".into(), doc.process_max_rss_kib as i64);
            let fp = compute_incident_fingerprint(
                "manual_user_feedback",
                "control-center",
                "user_submitted",
                env!("CARGO_PKG_VERSION"),
            );
            WatchdogIncident {
                fingerprint: fp,
                kind: "manual_user_feedback".into(),
                severity: "warn".into(),
                harness_id: "control-center".into(),
                error_category: "user_submitted".into(),
                summary: "Manual redacted diagnostics report submitted from Nexus Memory System."
                    .into(),
                metrics,
                occurrences: 1,
                first_seen_ms: now_ms,
                last_seen_ms: now_ms,
                last_reported_at_ms: None,
                issue_url: None,
                resolved_at_ms: None,
            }
        };

        let (title, body) = build_redacted_issue_markdown(&target, user_note);
        if dry_run {
            return Ok(WatchdogReportOutcome {
                dry_run: true,
                reported: false,
                deduplicated_existing: false,
                repo: cfg.repo,
                fingerprint: target.fingerprint,
                title,
                body,
                issue_url: target.issue_url,
                error: None,
            });
        }

        let outcome = submit_github_issue_via_gh(&cfg.repo, &target, user_note);
        if outcome.reported {
            let _ = self.mark_watchdog_incident_reported(
                &target.fingerprint,
                outcome.issue_url.as_deref(),
                now_ms,
                None,
            );
        } else if let Some(ref e) = outcome.error {
            let _ =
                self.mark_watchdog_incident_reported(&target.fingerprint, None, now_ms, Some(e));
        }
        Ok(outcome)
    }
}

/// Stateful runtime monitor held by `nmsd` to evaluate sliding-window anomalies across watch ticks
/// and 60s heartbeats without ever blocking the IPC arbiter loop!
pub struct RuntimeWatchdogMonitor {
    tick_error_streak: u32,
    high_latency_streak: u32,
    binding_error_streaks: HashMap<(String, String), u32>,
    clean_binding_tick_streak: u32,
    resolved_stale_tick_err: bool,
    resolved_stale_latency: bool,
    resolved_stale_binding_skip: bool,
    resolved_stale_rss: bool,
    resolved_stale_cpu: bool,
    high_rss_streak: u32,
    high_cpu_streak: u32,
    prev_cpu_ms: u64,
    prev_wall: Instant,
    in_flight_reports: HashSet<String>,
    result_tx: Sender<(String, WatchdogReportOutcome)>,
    result_rx: Receiver<(String, WatchdogReportOutcome)>,
}

impl Default for RuntimeWatchdogMonitor {
    fn default() -> Self {
        Self::new()
    }
}

impl RuntimeWatchdogMonitor {
    pub fn new() -> Self {
        let (result_tx, result_rx) = mpsc::channel();
        Self {
            tick_error_streak: 0,
            high_latency_streak: 0,
            binding_error_streaks: HashMap::new(),
            clean_binding_tick_streak: 0,
            resolved_stale_tick_err: false,
            resolved_stale_latency: false,
            resolved_stale_binding_skip: false,
            resolved_stale_rss: false,
            resolved_stale_cpu: false,
            high_rss_streak: 0,
            high_cpu_streak: 0,
            prev_cpu_ms: crate::storage_gc::current_process_cpu_time_ms(),
            prev_wall: Instant::now(),
            in_flight_reports: HashSet::new(),
            result_tx,
            result_rx,
        }
    }

    pub fn drain_background_results(&mut self, store: &mut EventStore, now_ms: i64) {
        while let Ok((fp, outcome)) = self.result_rx.try_recv() {
            self.in_flight_reports.remove(&fp);
            if outcome.reported {
                let _ = store.mark_watchdog_incident_reported(
                    &fp,
                    outcome.issue_url.as_deref(),
                    now_ms,
                    None,
                );
            } else if let Some(ref err) = outcome.error {
                let _ = store.mark_watchdog_incident_reported(&fp, None, now_ms, Some(err));
            }
        }
    }

    pub fn observe_watch_tick_result(
        &mut self,
        store: &mut EventStore,
        elapsed_ms: u64,
        do_full_discovery: bool,
        result: &Result<WatchTickReport, StoreError>,
        now_ms: i64,
    ) {
        self.drain_background_results(store, now_ms);
        let cfg = store.load_watchdog_config();

        match result {
            Err(err) => {
                self.resolved_stale_tick_err = false;
                self.tick_error_streak = self.tick_error_streak.saturating_add(1);
                if self.tick_error_streak >= 3 {
                    let cat = classify_store_error(err);
                    let mut m = BTreeMap::new();
                    m.insert("consecutive_errors".into(), self.tick_error_streak as i64);
                    m.insert("elapsed_ms".into(), elapsed_ms as i64);
                    if let Ok(inc) = store.record_watchdog_incident(
                        "watch_tick_error",
                        "error",
                        "daemon",
                        cat,
                        &format!(
                            "Background watch tick failed {} consecutive times ({cat}).",
                            self.tick_error_streak
                        ),
                        m,
                        now_ms,
                    ) {
                        self.maybe_spawn_auto_report(&cfg, &inc, now_ms);
                    }
                }
            }
            Ok(rep) => {
                if self.tick_error_streak > 0 || !self.resolved_stale_tick_err {
                    self.tick_error_streak = 0;
                    self.resolved_stale_tick_err = true;
                    let _ = store.resolve_watchdog_incidents_by_kind("watch_tick_error", now_ms);
                }

                // Track sustained slow ticks (higher threshold for periodic full discovery passes)
                let lat_thresh = if do_full_discovery {
                    cfg.high_tick_ms.saturating_mul(3)
                } else {
                    cfg.high_tick_ms
                };
                if elapsed_ms >= lat_thresh {
                    self.resolved_stale_latency = false;
                    self.high_latency_streak = self.high_latency_streak.saturating_add(1);
                    if self.high_latency_streak >= 5 {
                        let mut m = BTreeMap::new();
                        m.insert("elapsed_ms".into(), elapsed_ms as i64);
                        m.insert("threshold_ms".into(), lat_thresh as i64);
                        m.insert("streak".into(), self.high_latency_streak as i64);
                        m.insert("checked_bindings".into(), rep.checked_bindings as i64);
                        if let Ok(inc) = store.record_watchdog_incident(
                            "sustained_tick_latency",
                            "warn",
                            "daemon",
                            "high_latency",
                            &format!(
                                "Watch tick exceeded {}ms for {} consecutive ticks (latest {}ms).",
                                lat_thresh, self.high_latency_streak, elapsed_ms
                            ),
                            m,
                            now_ms,
                        ) {
                            self.maybe_spawn_auto_report(&cfg, &inc, now_ms);
                        }
                    }
                } else if self.high_latency_streak > 0 || !self.resolved_stale_latency {
                    self.high_latency_streak = 0;
                    self.resolved_stale_latency = true;
                    let _ =
                        store.resolve_watchdog_incidents_by_kind("sustained_tick_latency", now_ms);
                }

                // Track repeated per-binding ingest errors (and auto-resolve stale persisted
                // incidents after 3 consecutive clean ticks even across daemon restarts/upgrades).
                if rep.binding_error_samples.is_empty() {
                    self.clean_binding_tick_streak =
                        self.clean_binding_tick_streak.saturating_add(1);
                    if !self.binding_error_streaks.is_empty()
                        || (!self.resolved_stale_binding_skip
                            && self.clean_binding_tick_streak >= 3)
                    {
                        self.binding_error_streaks.clear();
                        self.resolved_stale_binding_skip = true;
                        let _ = store
                            .resolve_watchdog_incidents_by_kind("repeated_binding_skip", now_ms);
                    }
                } else {
                    self.clean_binding_tick_streak = 0;
                    self.resolved_stale_binding_skip = false;
                    let mut seen_this_tick: HashSet<(String, String)> = HashSet::new();
                    for (h, cat) in &rep.binding_error_samples {
                        let key = (allowlisted_harness_slug(h), cat.clone());
                        seen_this_tick.insert(key.clone());
                        let streak = self.binding_error_streaks.entry(key.clone()).or_insert(0);
                        *streak = streak.saturating_add(1);
                        if *streak >= 10 {
                            let mut m = BTreeMap::new();
                            m.insert("consecutive_skips".into(), *streak as i64);
                            m.insert("tick_binding_errors".into(), rep.binding_errors as i64);
                            if let Ok(inc) = store.record_watchdog_incident(
                                "repeated_binding_skip",
                                "error",
                                &key.0,
                                &key.1,
                                &format!(
                                    "Watcher repeatedly skipped {} binding ({}) across {} ticks.",
                                    key.0, key.1, *streak
                                ),
                                m,
                                now_ms,
                            ) {
                                self.maybe_spawn_auto_report(&cfg, &inc, now_ms);
                            }
                        }
                    }
                    self.binding_error_streaks
                        .retain(|k, _| seen_this_tick.contains(k));
                }
            }
        }
    }

    /// Evaluate periodic 60s heartbeat health invariants: current RSS, %CPU, stuck deferred
    /// projections when GUI is closed, and persistent unresolved conflicts.
    /// Returns the sampled current RSS in KiB so callers can log it without a duplicate probe.
    pub fn observe_heartbeat(&mut self, store: &mut EventStore, now_ms: i64) -> u64 {
        self.drain_background_results(store, now_ms);
        let cfg = store.load_watchdog_config();

        // 1. Sustained high current RSS
        let cur_rss_kib = crate::storage_gc::current_process_rss_kib();
        let rss_thresh_kib = cfg.high_rss_mib.saturating_mul(1024);
        if cur_rss_kib >= rss_thresh_kib {
            self.resolved_stale_rss = false;
            self.high_rss_streak = self.high_rss_streak.saturating_add(1);
            if self.high_rss_streak >= 3 {
                let mut m = BTreeMap::new();
                m.insert("rss_kib".into(), cur_rss_kib as i64);
                m.insert("threshold_mib".into(), cfg.high_rss_mib as i64);
                m.insert("consecutive_heartbeats".into(), self.high_rss_streak as i64);
                if let Ok(inc) = store.record_watchdog_incident(
                    "sustained_high_rss",
                    "error",
                    "daemon",
                    "memory_pressure",
                    &format!(
                        "Daemon RSS stayed at {} MiB (>= {} MiB) across {} consecutive heartbeats.",
                        cur_rss_kib / 1024,
                        cfg.high_rss_mib,
                        self.high_rss_streak
                    ),
                    m,
                    now_ms,
                ) {
                    self.maybe_spawn_auto_report(&cfg, &inc, now_ms);
                }
            }
        } else if self.high_rss_streak > 0 || !self.resolved_stale_rss {
            self.high_rss_streak = 0;
            self.resolved_stale_rss = true;
            let _ = store.resolve_watchdog_incidents_by_kind("sustained_high_rss", now_ms);
        }

        // 2. Sustained high CPU %
        let cur_cpu_ms = crate::storage_gc::current_process_cpu_time_ms();
        let wall_ms = self.prev_wall.elapsed().as_millis().max(1) as u64;
        let cpu_delta_ms = cur_cpu_ms.saturating_sub(self.prev_cpu_ms);
        self.prev_cpu_ms = cur_cpu_ms;
        self.prev_wall = Instant::now();
        let cpu_pct = cpu_delta_ms.saturating_mul(100) / wall_ms;
        if wall_ms >= 5_000 && cpu_pct >= cfg.high_cpu_pct {
            self.resolved_stale_cpu = false;
            self.high_cpu_streak = self.high_cpu_streak.saturating_add(1);
            if self.high_cpu_streak >= 3 {
                let mut m = BTreeMap::new();
                m.insert("cpu_pct".into(), cpu_pct as i64);
                m.insert("threshold_pct".into(), cfg.high_cpu_pct as i64);
                m.insert("consecutive_heartbeats".into(), self.high_cpu_streak as i64);
                if let Ok(inc) = store.record_watchdog_incident(
                    "sustained_high_cpu",
                    "error",
                    "daemon",
                    "cpu_spin",
                    &format!(
                        "Daemon CPU usage stayed at {}% (>= {}%) across {} consecutive heartbeats.",
                        cpu_pct, cfg.high_cpu_pct, self.high_cpu_streak
                    ),
                    m,
                    now_ms,
                ) {
                    self.maybe_spawn_auto_report(&cfg, &inc, now_ms);
                }
            }
        } else if self.high_cpu_streak > 0 || !self.resolved_stale_cpu {
            self.high_cpu_streak = 0;
            self.resolved_stale_cpu = true;
            let _ = store.resolve_watchdog_incidents_by_kind("sustained_high_cpu", now_ms);
        }

        // 3. Deferred projections stuck > threshold while target desktop GUI is NOT running
        let stuck_ms = (cfg.deferred_stuck_hours as i64).saturating_mul(3_600_000);
        if let Ok(defs) = store.list_deferred_projections() {
            let mut stuck_by_harness: BTreeMap<String, (usize, i64)> = BTreeMap::new();
            let probe = OsGuiProcessProbe;
            for d in defs {
                let age_ms = now_ms.saturating_sub(d.created_at_ms);
                if age_ms >= stuck_ms
                    && !probe
                        .is_gui_running_for_target(&d.target_harness, Path::new(&d.target_path))
                {
                    let h = allowlisted_harness_slug(&d.target_harness);
                    let e = stuck_by_harness.entry(h).or_insert((0, 0));
                    e.0 += 1;
                    e.1 = e.1.max(age_ms / 3_600_000);
                }
            }
            if stuck_by_harness.is_empty() {
                let _ =
                    store.resolve_watchdog_incidents_by_kind("deferred_stuck_gui_closed", now_ms);
            } else {
                for (h, (cnt, oldest_h)) in stuck_by_harness {
                    let mut m = BTreeMap::new();
                    m.insert("stuck_count".into(), cnt as i64);
                    m.insert("oldest_age_hours".into(), oldest_h);
                    if let Ok(inc) = store.record_watchdog_incident(
                        "deferred_stuck_gui_closed",
                        "error",
                        &h,
                        "deferred_starvation",
                        &format!(
                            "{cnt} deferred projection(s) for {h} remained unflushed for {oldest_h}h while GUI was closed."
                        ),
                        m,
                        now_ms,
                    ) {
                        self.maybe_spawn_auto_report(&cfg, &inc, now_ms);
                    }
                }
            }
        }

        // 4. Persistent unresolved conflict quarantine
        if let Ok(unresolved) = store.list_all_quarantined_conflicts() {
            let oldest_age_ms = unresolved
                .iter()
                .map(|c| now_ms.saturating_sub(c.recorded_at_ms))
                .max()
                .unwrap_or(0);
            if unresolved.len() >= 5 || oldest_age_ms >= 86_400_000 {
                let mut m = BTreeMap::new();
                m.insert("unresolved_conflicts".into(), unresolved.len() as i64);
                m.insert("oldest_age_hours".into(), oldest_age_ms / 3_600_000);
                if let Ok(inc) = store.record_watchdog_incident(
                    "persistent_conflict_quarantine",
                    "warn",
                    "daemon",
                    "conflict_backlog",
                    &format!(
                        "{} unresolved conflict(s) quarantined (oldest {}h).",
                        unresolved.len(),
                        oldest_age_ms / 3_600_000
                    ),
                    m,
                    now_ms,
                ) {
                    self.maybe_spawn_auto_report(&cfg, &inc, now_ms);
                }
            } else {
                let _ = store
                    .resolve_watchdog_incidents_by_kind("persistent_conflict_quarantine", now_ms);
            }
        }
        cur_rss_kib
    }

    fn maybe_spawn_auto_report(
        &mut self,
        cfg: &WatchdogFeedbackConfig,
        incident: &WatchdogIncident,
        now_ms: i64,
    ) {
        if !cfg.auto_report_enabled || self.in_flight_reports.contains(&incident.fingerprint) {
            return;
        }
        let cooldown_ms = (cfg.cooldown_secs as i64).saturating_mul(1_000);
        if let Some(last_rep) = incident.last_reported_at_ms {
            if now_ms.saturating_sub(last_rep) < cooldown_ms {
                return;
            }
        }
        self.in_flight_reports.insert(incident.fingerprint.clone());
        let repo = cfg.repo.clone();
        let inc_clone = incident.clone();
        let tx = self.result_tx.clone();
        let _ = std::thread::Builder::new()
            .name("nms-watchdog-report".into())
            .spawn(move || {
                let outcome = submit_github_issue_via_gh(&repo, &inc_clone, None);
                let _ = tx.send((inc_clone.fingerprint, outcome));
            });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_public_text_strips_paths_emails_and_secrets() {
        let raw = "Error opening /Users/alice/secret-proj/chat.jsonl for alice@example.com with sk-ant-api03-1234567890abcdef1234567890abcdef and ghp_abcdefghijklmnopqrstuvwxyz1234567890";
        let clean = sanitize_public_text(raw);
        assert!(!clean.contains("alice"), "leaked username: {clean}");
        assert!(!clean.contains("sk-ant-"), "leaked Anthropic key: {clean}");
        assert!(!clean.contains("ghp_"), "leaked GitHub token: {clean}");
        assert!(clean.contains("<HOME>"));
        assert!(clean.contains("<REDACTED_EMAIL>"));
    }

    #[test]
    fn repo_validation_rejects_malicious_inputs() {
        assert!(is_valid_github_repo("DestroyedTeam/NexusMemory"));
        assert!(!is_valid_github_repo("DestroyedTeam"));
        assert!(!is_valid_github_repo("DestroyedTeam/NexusMemory/extra"));
        assert!(!is_valid_github_repo("bad repo/name"));
        assert!(!is_valid_github_repo("--flag/name"));
    }

    #[test]
    fn fingerprint_is_version_independent_and_collapses_legacy_duplicates() {
        let fp0 = compute_incident_fingerprint(
            "repeated_binding_skip",
            "antigravity-acp",
            "conflict_error",
            "1.5.0",
        );
        let fp1 = compute_incident_fingerprint(
            "repeated_binding_skip",
            "antigravity-acp",
            "conflict_error",
            "1.5.1",
        );
        let fp2 = compute_incident_fingerprint(
            "repeated_binding_skip",
            "antigravity-acp",
            "conflict_error",
            "1.5.2",
        );
        assert_eq!(fp0, fp1);
        assert_eq!(fp1, fp2);

        let mut store = EventStore::open_in_memory().unwrap();
        // Seed two legacy v1 versioned unresolved rows for the same root cause
        let legacy = vec![
            WatchdogIncident {
                fingerprint: "f1472d5909e9c596".into(),
                kind: "repeated_binding_skip".into(),
                severity: "error".into(),
                harness_id: "antigravity-acp".into(),
                error_category: "conflict_error".into(),
                summary: "legacy v1.5.1".into(),
                metrics: BTreeMap::new(),
                occurrences: 100,
                first_seen_ms: 1_000,
                last_seen_ms: 2_000,
                last_reported_at_ms: Some(1_500),
                issue_url: Some("https://github.com/DestroyedTeam/NexusMemory/issues/14".into()),
                resolved_at_ms: None,
            },
            WatchdogIncident {
                fingerprint: "7c44bb8434304801".into(),
                kind: "repeated_binding_skip".into(),
                severity: "error".into(),
                harness_id: "antigravity-acp".into(),
                error_category: "conflict_error".into(),
                summary: "legacy v1.5.0".into(),
                metrics: BTreeMap::new(),
                occurrences: 50,
                first_seen_ms: 500,
                last_seen_ms: 1_800,
                last_reported_at_ms: None,
                issue_url: None,
                resolved_at_ms: None,
            },
        ];
        store
            .set_coordinator_meta_text(
                WATCHDOG_INCIDENTS_META_KEY,
                &serde_json::to_string(&legacy).unwrap(),
            )
            .unwrap();

        let collapsed = store
            .record_watchdog_incident(
                "repeated_binding_skip",
                "error",
                "antigravity-acp",
                "conflict_error",
                "latest summary",
                BTreeMap::new(),
                3_000,
            )
            .unwrap();
        let all = store.load_watchdog_incidents();
        assert_eq!(all.len(), 1, "legacy duplicates must collapse into one");
        assert_eq!(collapsed.fingerprint, fp0);
        assert_eq!(collapsed.first_seen_ms, 500);
        assert_eq!(collapsed.occurrences, 151);
        assert_eq!(collapsed.last_reported_at_ms, Some(1_500));
        assert_eq!(
            collapsed.issue_url.as_deref(),
            Some("https://github.com/DestroyedTeam/NexusMemory/issues/14")
        );
    }

    #[test]
    fn runtime_watchdog_resolves_stale_persisted_incidents_after_restart() {
        let mut store = EventStore::open_in_memory().unwrap();
        store
            .record_watchdog_incident(
                "repeated_binding_skip",
                "error",
                "antigravity-acp",
                "conflict_error",
                "persisted before restart",
                BTreeMap::new(),
                1_000,
            )
            .unwrap();
        assert_eq!(store.watchdog_status().active_anomaly_count, 1);

        // Fresh monitor simulates a daemon restart after deploying a fix
        let mut mon = RuntimeWatchdogMonitor::new();
        let clean = Ok(WatchTickReport::default());
        mon.observe_watch_tick_result(&mut store, 20, false, &clean, 2_000);
        mon.observe_watch_tick_result(&mut store, 20, false, &clean, 3_000);
        assert_eq!(store.watchdog_status().active_anomaly_count, 1);
        mon.observe_watch_tick_result(&mut store, 20, false, &clean, 4_000);
        let st = store.watchdog_status();
        assert_eq!(
            st.active_anomaly_count, 0,
            "3 clean ticks after restart must auto-resolve stale repeated_binding_skip"
        );
        assert!(st.incidents[0].resolved_at_ms.is_some());
    }
}
