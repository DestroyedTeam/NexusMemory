//! Open Nexus Adapter SDK (`nexus.adapter/v1`): Declarative, Zero-AI Plugin Runtime.
//!
//! Allows any emerging AI coding Harness (JSONL or JSON transcript format) to integrate with
//! Nexus Memory's Canonical Event Store, Echo Guard, FTS5 search, and cross-Harness projection
//! mesh via a single declarative JSON manifest — with zero Rust recompilation and strict security
//! validation (no path traversal, no symlinks, no embedded plaintext credentials).

use crate::adapters::{
    atomic_write_private, coalesce_turns_from_events, sha256_hex, IngestReport, ProjectionReport,
};
use crate::coordinator::ProcessLivenessProbe;
use crate::resources::{redact_text, sanitize_single_segment};
use crate::store::{EventDraft, EventStore, StoreError};
use crate::time_util::{epoch_ms_to_rfc3339, now_rfc3339_utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Component, Path, PathBuf};

pub const ADAPTER_SDK_SCHEMA_ID: &str = "nexus.adapter/v1";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RelPathPair {
    pub user: String,
    pub project: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdapterFieldMapping {
    /// JSON Pointer (RFC 6901, e.g. "/role" or "/message/role") for message role.
    pub role_pointer: String,
    /// JSON Pointer (e.g. "/content" or "/message/text") for message text.
    pub text_pointer: String,
    /// Optional JSON Pointer for RFC 3339 timestamp.
    #[serde(default)]
    pub timestamp_pointer: Option<String>,
    /// Optional JSON Pointer for session title (on header record or JSON envelope).
    #[serde(default)]
    pub title_pointer: Option<String>,
    /// Optional JSON Pointer for workspace `cwd`.
    #[serde(default)]
    pub cwd_pointer: Option<String>,
    /// Required when `storage_kind == "json"`: JSON Pointer to messages array (e.g. "/messages").
    #[serde(default)]
    pub messages_array_pointer: Option<String>,
    /// Optional role normalization map (e.g. `{"human": "user", "model": "assistant"}`).
    #[serde(default)]
    pub role_map: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdapterProjectionSpec {
    /// Output format: `"jsonl_records"` or `"json_envelope"`.
    pub format: String,
    #[serde(default = "default_role_key")]
    pub role_key: String,
    #[serde(default = "default_text_key")]
    pub text_key: String,
    #[serde(default = "default_ts_key")]
    pub timestamp_key: String,
    #[serde(default = "default_messages_key")]
    pub messages_key: String,
    #[serde(default = "default_title_key")]
    pub title_key: String,
    #[serde(default = "default_cwd_key")]
    pub cwd_key: String,
    #[serde(default = "default_session_id_key")]
    pub session_id_key: String,
}

fn default_role_key() -> String {
    "role".into()
}
fn default_text_key() -> String {
    "content".into()
}
fn default_ts_key() -> String {
    "timestamp".into()
}
fn default_messages_key() -> String {
    "messages".into()
}
fn default_title_key() -> String {
    "title".into()
}
fn default_cwd_key() -> String {
    "cwd".into()
}
fn default_session_id_key() -> String {
    "session_id".into()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeclarativeAdapterManifest {
    pub schema: String,
    pub adapter_id: String,
    pub display_name: String,
    #[serde(default = "default_version")]
    pub version: String,
    /// `"jsonl"` or `"json"`.
    pub storage_kind: String,
    /// Relative directory under `$HOME` where native session transcripts live (e.g. `.myagent/sessions`).
    pub session_dir_rel: String,
    /// Transcript file extension without leading dot (`"jsonl"` or `"json"`).
    pub file_extension: String,
    pub field_mapping: AdapterFieldMapping,
    pub projection: AdapterProjectionSpec,
    #[serde(default)]
    pub skills_rel_paths: Option<RelPathPair>,
    #[serde(default)]
    pub mcp_config_rel_paths: Option<RelPathPair>,
    #[serde(default)]
    pub rules_rel_paths: Option<RelPathPair>,
    #[serde(default)]
    pub gui_process_tokens: Vec<String>,
    #[serde(default)]
    pub notes: Option<String>,
}

fn default_version() -> String {
    "1.0.0".into()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdapterValidationReport {
    pub valid: bool,
    pub adapter_id: String,
    pub errors: Vec<String>,
    pub warnings: Vec<String>,
}

fn validate_safe_rel_path(rel: &str, field: &str, errors: &mut Vec<String>) {
    if rel.trim().is_empty() || rel.contains('\0') {
        errors.push(format!(
            "{field} must be a non-empty relative path without NUL bytes"
        ));
        return;
    }
    let p = Path::new(rel);
    if p.is_absolute() {
        errors.push(format!("{field} must be relative, not absolute: {rel}"));
        return;
    }
    for comp in p.components() {
        if !matches!(comp, Component::Normal(_)) {
            errors.push(format!(
                "{field} contains forbidden path traversal component: {rel}"
            ));
            return;
        }
    }
}

fn validate_json_pointer(ptr: &str, field: &str, errors: &mut Vec<String>) {
    if !ptr.starts_with('/') || ptr.len() < 2 {
        errors.push(format!(
            "{field} must be a valid RFC 6901 JSON Pointer starting with '/': '{ptr}'"
        ));
    }
}

/// Deterministically validate a declarative Adapter manifest for schema conformance & security.
pub fn validate_adapter_manifest(manifest: &DeclarativeAdapterManifest) -> AdapterValidationReport {
    let mut errors = Vec::new();
    let mut warnings = Vec::new();

    if manifest.schema != ADAPTER_SDK_SCHEMA_ID {
        errors.push(format!(
            "unsupported schema '{}'; expected '{ADAPTER_SDK_SCHEMA_ID}'",
            manifest.schema
        ));
    }

    let id = &manifest.adapter_id;
    let valid_id = (2..=48).contains(&id.len())
        && id
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_');
    if !valid_id {
        errors.push(format!(
            "adapter_id '{id}' must match ^[a-z0-9][a-z0-9_-]{{1,47}}$"
        ));
    }
    if manifest.display_name.trim().is_empty() {
        errors.push("display_name must not be empty".into());
    }

    if !matches!(manifest.storage_kind.as_str(), "jsonl" | "json") {
        errors.push(format!(
            "storage_kind '{}' must be 'jsonl' or 'json'",
            manifest.storage_kind
        ));
    }
    if !matches!(manifest.file_extension.as_str(), "jsonl" | "json") {
        errors.push(format!(
            "file_extension '{}' must be 'jsonl' or 'json'",
            manifest.file_extension
        ));
    }
    validate_safe_rel_path(&manifest.session_dir_rel, "session_dir_rel", &mut errors);

    validate_json_pointer(
        &manifest.field_mapping.role_pointer,
        "field_mapping.role_pointer",
        &mut errors,
    );
    validate_json_pointer(
        &manifest.field_mapping.text_pointer,
        "field_mapping.text_pointer",
        &mut errors,
    );
    if let Some(ref tp) = manifest.field_mapping.timestamp_pointer {
        validate_json_pointer(tp, "field_mapping.timestamp_pointer", &mut errors);
    }
    if let Some(ref tp) = manifest.field_mapping.title_pointer {
        validate_json_pointer(tp, "field_mapping.title_pointer", &mut errors);
    }
    if let Some(ref cp) = manifest.field_mapping.cwd_pointer {
        validate_json_pointer(cp, "field_mapping.cwd_pointer", &mut errors);
    }
    if manifest.storage_kind == "json" {
        match &manifest.field_mapping.messages_array_pointer {
            Some(mp) => {
                validate_json_pointer(mp, "field_mapping.messages_array_pointer", &mut errors)
            }
            None => errors.push(
                "field_mapping.messages_array_pointer is required when storage_kind == 'json'"
                    .into(),
            ),
        }
    }

    if !matches!(
        manifest.projection.format.as_str(),
        "jsonl_records" | "json_envelope"
    ) {
        errors.push(format!(
            "projection.format '{}' must be 'jsonl_records' or 'json_envelope'",
            manifest.projection.format
        ));
    }

    for (pair_opt, label) in [
        (&manifest.skills_rel_paths, "skills_rel_paths"),
        (&manifest.mcp_config_rel_paths, "mcp_config_rel_paths"),
        (&manifest.rules_rel_paths, "rules_rel_paths"),
    ] {
        if let Some(pair) = pair_opt {
            validate_safe_rel_path(&pair.user, &format!("{label}.user"), &mut errors);
            validate_safe_rel_path(&pair.project, &format!("{label}.project"), &mut errors);
        }
    }

    // Refuse any manifest containing embedded plaintext secrets!
    if let Ok(serialized) = serde_json::to_string(manifest) {
        let (_, redactions) = redact_text(&serialized);
        if !redactions.is_empty() {
            errors.push(format!(
                "manifest contains embedded plaintext credential patterns ({redactions:?}); remove secrets before installing"
            ));
        }
    }

    if manifest.gui_process_tokens.is_empty() {
        warnings.push("gui_process_tokens is empty (CLI-only adapter assumed)".into());
    }

    AdapterValidationReport {
        valid: errors.is_empty(),
        adapter_id: manifest.adapter_id.clone(),
        errors,
        warnings,
    }
}

/// Load & parse a declarative adapter manifest from a JSON file on disk.
pub fn load_adapter_manifest_file(path: &Path) -> Result<DeclarativeAdapterManifest, StoreError> {
    let raw = fs::read_to_string(path)?;
    serde_json::from_str::<DeclarativeAdapterManifest>(&raw)
        .map_err(|e| StoreError::State(format!("parse adapter manifest {}: {e}", path.display())))
}

/// Validate and install a declarative adapter manifest into `<adapters_dir>/<adapter_id>.adapter.json` (`0600`).
pub fn install_adapter_manifest(
    adapters_dir: &Path,
    manifest: &DeclarativeAdapterManifest,
) -> Result<PathBuf, StoreError> {
    let rep = validate_adapter_manifest(manifest);
    if !rep.valid {
        return Err(StoreError::Conflict(format!(
            "invalid adapter manifest '{}': {}",
            manifest.adapter_id,
            rep.errors.join("; ")
        )));
    }
    fs::create_dir_all(adapters_dir)?;
    #[cfg(unix)]
    {
        let mut perms = fs::metadata(adapters_dir)?.permissions();
        perms.set_mode(0o700);
        let _ = fs::set_permissions(adapters_dir, perms);
    }
    let safe_id = sanitize_single_segment(&manifest.adapter_id, "adapter");
    let dst = adapters_dir.join(format!("{safe_id}.adapter.json"));
    let mut bytes = serde_json::to_vec_pretty(manifest)
        .map_err(|e| StoreError::State(format!("serialize adapter manifest: {e}")))?;
    bytes.push(b'\n');
    atomic_write_private(&dst, &bytes)?;
    Ok(dst)
}

/// Remove an installed declarative adapter manifest by `adapter_id`.
pub fn remove_adapter_manifest(adapters_dir: &Path, adapter_id: &str) -> Result<bool, StoreError> {
    let safe_id = sanitize_single_segment(adapter_id, "adapter");
    let dst = adapters_dir.join(format!("{safe_id}.adapter.json"));
    if dst.is_file() {
        fs::remove_file(&dst)?;
        Ok(true)
    } else {
        Ok(false)
    }
}

/// List all valid installed declarative adapter manifests sorted by `adapter_id`.
pub fn list_installed_adapters(
    adapters_dir: &Path,
) -> Result<Vec<DeclarativeAdapterManifest>, StoreError> {
    if !adapters_dir.is_dir() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for ent in fs::read_dir(adapters_dir)?.flatten() {
        let p = ent.path();
        if p.is_file()
            && p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.ends_with(".adapter.json"))
        {
            if let Ok(m) = load_adapter_manifest_file(&p) {
                if validate_adapter_manifest(&m).valid {
                    out.push(m);
                }
            }
        }
    }
    out.sort_by(|a, b| a.adapter_id.cmp(&b.adapter_id));
    Ok(out)
}

/// Load a specific installed declarative adapter by `adapter_id`.
pub fn load_installed_adapter(
    adapters_dir: &Path,
    adapter_id: &str,
) -> Result<DeclarativeAdapterManifest, StoreError> {
    let safe_id = sanitize_single_segment(adapter_id, "adapter");
    let dst = adapters_dir.join(format!("{safe_id}.adapter.json"));
    if !dst.is_file() {
        return Err(StoreError::NotFound(format!(
            "declarative adapter '{adapter_id}' not installed in {}",
            adapters_dir.display()
        )));
    }
    load_adapter_manifest_file(&dst)
}

/// Discover native session files for a declarative adapter under `home_root`.
pub fn discover_declarative_sessions(
    manifest: &DeclarativeAdapterManifest,
    home_root: &Path,
) -> Vec<(String, PathBuf)> {
    let root = home_root.join(&manifest.session_dir_rel);
    if !root.is_dir() {
        return Vec::new();
    }
    let mut found = Vec::new();
    let mut stack = vec![root];
    while let Some(dir) = stack.pop() {
        let Ok(rd) = fs::read_dir(&dir) else {
            continue;
        };
        let mut entries: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
        entries.sort();
        for p in entries {
            let Ok(meta) = fs::symlink_metadata(&p) else {
                continue;
            };
            if meta.file_type().is_symlink() {
                continue;
            }
            if meta.is_dir() {
                stack.push(p);
            } else if meta.is_file()
                && p.extension().and_then(|e| e.to_str()) == Some(manifest.file_extension.as_str())
            {
                if let Some(stem) = p.file_stem().and_then(|s| s.to_str()) {
                    found.push((stem.to_string(), p));
                }
            }
        }
    }
    found
}

fn extract_str_by_pointer(val: &Value, ptr: &str) -> Option<String> {
    let target = val.pointer(ptr)?;
    match target {
        Value::String(s) => Some(s.clone()),
        Value::Array(arr) => {
            let parts: Vec<&str> = arr
                .iter()
                .filter_map(|item| {
                    item.as_str()
                        .or_else(|| item.get("text").and_then(Value::as_str))
                })
                .collect();
            if parts.is_empty() {
                None
            } else {
                Some(parts.join("\n"))
            }
        }
        _ => None,
    }
}

fn normalize_role(raw: &str, role_map: &BTreeMap<String, String>) -> String {
    let trimmed = raw.trim();
    if let Some(mapped) = role_map.get(trimmed) {
        return mapped.clone();
    }
    let lower = trimmed.to_ascii_lowercase();
    if let Some(mapped) = role_map.get(&lower) {
        return mapped.clone();
    }
    match lower.as_str() {
        "user" | "human" => "user".into(),
        "assistant" | "model" | "ai" | "agent" => "assistant".into(),
        "system" => "system".into(),
        _ => "user".into(),
    }
}

/// Ingest a native transcript described by `manifest` into Nexus Canonical `EventStore`, honoring
/// Echo Guards, half-line safety, and secret redaction.
#[allow(clippy::too_many_arguments)]
pub fn ingest_declarative_session(
    store: &mut EventStore,
    manifest: &DeclarativeAdapterManifest,
    session_id: &str,
    native_session_id: &str,
    path: &Path,
    lease_id: Option<&str>,
    now_ms: i64,
    probe: &dyn ProcessLivenessProbe,
) -> Result<IngestReport, StoreError> {
    let val_rep = validate_adapter_manifest(manifest);
    if !val_rep.valid {
        return Err(StoreError::Conflict(format!(
            "refusing ingest with invalid adapter manifest '{}': {}",
            manifest.adapter_id,
            val_rep.errors.join("; ")
        )));
    }
    let bytes = fs::read(path)?;
    let locator = path.to_string_lossy().into_owned();
    let digest = sha256_hex(&bytes);
    if let Some(suppressed) = store.check_echo_guard(
        session_id,
        &manifest.adapter_id,
        &locator,
        &digest,
        bytes.len() as u64,
    )? {
        return Ok(suppressed);
    }

    let now_iso = epoch_ms_to_rfc3339(now_ms).unwrap_or_else(|_| now_rfc3339_utc());
    let mut drafts = Vec::new();
    let mut title_seen: Option<String> = None;
    let mut cwd_seen: Option<String> = None;
    let mut records: Vec<(usize, Value)> = Vec::new();

    if manifest.storage_kind == "jsonl" {
        let text = String::from_utf8_lossy(&bytes);
        for (idx, line) in text.lines().enumerate() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
                if title_seen.is_none() {
                    if let Some(ref tp) = manifest.field_mapping.title_pointer {
                        title_seen =
                            extract_str_by_pointer(&v, tp).filter(|s| !s.trim().is_empty());
                    }
                }
                if cwd_seen.is_none() {
                    if let Some(ref cp) = manifest.field_mapping.cwd_pointer {
                        cwd_seen = extract_str_by_pointer(&v, cp).filter(|s| !s.trim().is_empty());
                    }
                }
                records.push((idx, v));
            }
        }
    } else {
        let doc: Value = serde_json::from_slice(&bytes).map_err(|e| {
            StoreError::State(format!("invalid JSON transcript {}: {e}", path.display()))
        })?;
        if let Some(ref tp) = manifest.field_mapping.title_pointer {
            title_seen = extract_str_by_pointer(&doc, tp).filter(|s| !s.trim().is_empty());
        }
        if let Some(ref cp) = manifest.field_mapping.cwd_pointer {
            cwd_seen = extract_str_by_pointer(&doc, cp).filter(|s| !s.trim().is_empty());
        }
        let arr_ptr = manifest
            .field_mapping
            .messages_array_pointer
            .as_deref()
            .unwrap_or("/messages");
        if let Some(arr) = doc.pointer(arr_ptr).and_then(Value::as_array) {
            for (idx, item) in arr.iter().enumerate() {
                records.push((idx, item.clone()));
            }
        }
    }

    let existing_events = store.list_session(session_id)?;
    let existing_pairs: Vec<(String, String)> = coalesce_turns_from_events(&existing_events)
        .0
        .into_iter()
        .map(|t| (t.role, t.text.trim().to_string()))
        .collect();

    let mut parsed_msgs = Vec::new();
    for (idx, rec) in records {
        let Some(raw_role) = extract_str_by_pointer(&rec, &manifest.field_mapping.role_pointer)
        else {
            continue;
        };
        let Some(raw_text) = extract_str_by_pointer(&rec, &manifest.field_mapping.text_pointer)
        else {
            continue;
        };
        let (safe_text, _) = redact_text(raw_text.trim());
        if safe_text.is_empty() {
            continue;
        }
        let role = normalize_role(&raw_role, &manifest.field_mapping.role_map);
        let ts = manifest
            .field_mapping
            .timestamp_pointer
            .as_deref()
            .and_then(|p| extract_str_by_pointer(&rec, p))
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| now_iso.clone());
        parsed_msgs.push((idx, role, safe_text, ts));
    }

    if existing_events.is_empty() && (title_seen.is_some() || cwd_seen.is_some()) {
        let mut mp = BTreeMap::new();
        mp.insert(
            "source_harness".into(),
            Value::String(manifest.adapter_id.clone()),
        );
        if let Some(t) = title_seen {
            mp.insert("title".into(), Value::String(t));
        }
        if let Some(c) = cwd_seen {
            mp.insert("cwd".into(), Value::String(c));
        }
        drafts.push(EventDraft {
            event_id: format!("sdk-{}-{session_id}-meta", manifest.adapter_id),
            session_id: session_id.into(),
            actor_id: format!("ingest:{}", manifest.adapter_id),
            fencing_token: "1".into(),
            event_type: "session.created".into(),
            recorded_at: now_iso.clone(),
            payload: mp,
        });
    }

    let mut matched_prefix = 0usize;
    while matched_prefix < existing_pairs.len() && matched_prefix < parsed_msgs.len() {
        if existing_pairs[matched_prefix].0 == parsed_msgs[matched_prefix].1
            && existing_pairs[matched_prefix].1 == parsed_msgs[matched_prefix].2
        {
            matched_prefix += 1;
        } else {
            break;
        }
    }

    for (idx, role, text, ts) in parsed_msgs.into_iter().skip(matched_prefix) {
        let mut p = BTreeMap::new();
        p.insert("role".into(), Value::String(role));
        p.insert("text".into(), Value::String(text));
        p.insert(
            "source_harness".into(),
            Value::String(manifest.adapter_id.clone()),
        );
        drafts.push(EventDraft {
            event_id: format!("sdk-{}-{session_id}-m-{idx}", manifest.adapter_id),
            session_id: session_id.into(),
            actor_id: format!("ingest:{}", manifest.adapter_id),
            fencing_token: "1".into(),
            event_type: "message.appended".into(),
            recorded_at: ts,
            payload: p,
        });
    }

    store.commit_ingested_drafts(
        session_id,
        &manifest.adapter_id,
        native_session_id,
        &locator,
        bytes.len() as u64,
        drafts,
        lease_id,
        now_ms,
        probe,
    )
}

/// Project a canonical session into a declarative Adapter's native JSONL or JSON format with
/// atomic `0600` writes and Echo Guard registration.
#[allow(clippy::too_many_arguments)]
pub fn project_declarative_session(
    store: &mut EventStore,
    manifest: &DeclarativeAdapterManifest,
    session_id: &str,
    native_session_id: &str,
    target_path: &Path,
    cwd: &str,
    now_ms: i64,
) -> Result<ProjectionReport, StoreError> {
    let val_rep = validate_adapter_manifest(manifest);
    if !val_rep.valid {
        return Err(StoreError::Conflict(format!(
            "refusing projection with invalid adapter manifest '{}': {}",
            manifest.adapter_id,
            val_rep.errors.join("; ")
        )));
    }
    let events = store.list_session(session_id)?;
    let head_seq = events.last().map(|e| e.sequence).unwrap_or(0);
    let meta = store.session_metadata(session_id)?;
    let title = meta
        .as_ref()
        .map(|m| m.title.clone())
        .unwrap_or_else(|| session_id.into());
    let ws = meta
        .as_ref()
        .and_then(|m| m.workspace_cwd.clone())
        .unwrap_or_else(|| cwd.to_string());
    let (turns, merged_count) = coalesce_turns_from_events(&events);
    let spec = &manifest.projection;

    let payload_bytes = if spec.format == "jsonl_records" {
        let mut lines = Vec::with_capacity(turns.len() + 1);
        let mut header = Map::new();
        header.insert("type".into(), Value::String("session_meta".into()));
        header.insert(
            spec.session_id_key.clone(),
            Value::String(native_session_id.into()),
        );
        header.insert(spec.title_key.clone(), Value::String(title));
        header.insert(spec.cwd_key.clone(), Value::String(ws));
        lines.push(serde_json::to_string(&Value::Object(header)).unwrap());
        for t in turns {
            let mut rec = Map::new();
            rec.insert(spec.role_key.clone(), Value::String(t.role));
            rec.insert(spec.text_key.clone(), Value::String(t.text));
            rec.insert(spec.timestamp_key.clone(), Value::String(t.timestamp));
            lines.push(serde_json::to_string(&Value::Object(rec)).unwrap());
        }
        let mut b = lines.join("\n").into_bytes();
        b.push(b'\n');
        b
    } else {
        let mut msgs = Vec::with_capacity(turns.len());
        for t in turns {
            let mut rec = Map::new();
            rec.insert(spec.role_key.clone(), Value::String(t.role));
            rec.insert(spec.text_key.clone(), Value::String(t.text));
            rec.insert(spec.timestamp_key.clone(), Value::String(t.timestamp));
            msgs.push(Value::Object(rec));
        }
        let mut root = Map::new();
        root.insert(
            spec.session_id_key.clone(),
            Value::String(native_session_id.into()),
        );
        root.insert(spec.title_key.clone(), Value::String(title));
        root.insert(spec.cwd_key.clone(), Value::String(ws));
        root.insert(spec.messages_key.clone(), Value::Array(msgs));
        root.insert(
            "exported_by".into(),
            json!(format!("nexus-adapter-sdk:{}", manifest.adapter_id)),
        );
        let mut b = serde_json::to_vec_pretty(&Value::Object(root)).unwrap();
        b.push(b'\n');
        b
    };

    atomic_write_private(target_path, &payload_bytes)?;
    let digest = sha256_hex(&payload_bytes);
    let locator = target_path.to_string_lossy().into_owned();
    store.record_projection_state(
        session_id,
        &manifest.adapter_id,
        native_session_id,
        &locator,
        payload_bytes.len() as u64,
        head_seq,
        &digest,
        now_ms,
    )?;

    Ok(ProjectionReport {
        session_id: session_id.into(),
        target_harness: manifest.adapter_id.clone(),
        native_locator: locator,
        projected_sequence: head_seq,
        written_bytes: payload_bytes.len(),
        content_sha256: digest,
        merged_consecutive_turns: merged_count,
    })
}
