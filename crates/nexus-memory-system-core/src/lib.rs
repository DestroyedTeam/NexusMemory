//! Rust conformance implementation for `nexus.session-event.v1`.
//! This validates envelopes and chains; it does not persist events or grant locks.
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, fmt};
use time::{format_description::well_known::Rfc3339, OffsetDateTime};

pub const SCHEMA_ID: &str = "nexus.session-event.v1";
pub const GENESIS_HASH: &str = "0000000000000000000000000000000000000000000000000000000000000000";
const MAX_SAFE_SEQUENCE: u64 = 9_007_199_254_740_991;
const EVENT_TYPES: &[&str] = &[
    "session.created",
    "session.forked",
    "session.archived",
    "turn.submitted",
    "turn.started",
    "message.appended",
    "turn.completed",
    "turn.failed",
    "conflict.recorded",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProtocolError(pub String);
impl fmt::Display for ProtocolError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for ProtocolError {}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct SessionEvent {
    pub schema: String,
    pub event_id: String,
    pub session_id: String,
    pub sequence: u64,
    pub actor_id: String,
    pub fencing_token: String,
    pub event_type: String,
    pub recorded_at: String,
    pub payload: BTreeMap<String, Value>,
    pub prev_hash: String,
    pub event_hash: String,
}

fn valid_id(value: &str, field: &str) -> Result<(), ProtocolError> {
    if value.trim().is_empty() || value.len() > 256 || value.chars().any(char::is_control) {
        return Err(ProtocolError(format!(
            "{field} must be a non-empty <=256-char string without controls"
        )));
    }
    Ok(())
}
fn valid_hash(value: &str, field: &str) -> Result<(), ProtocolError> {
    if value.len() != 64
        || !value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err(ProtocolError(format!(
            "{field} must be lowercase SHA-256 hex"
        )));
    }
    Ok(())
}
fn validate_json_value(value: &Value, path: &str) -> Result<(), ProtocolError> {
    match value {
        Value::Null | Value::Bool(_) | Value::String(_) => Ok(()),
        Value::Number(n) => {
            let safe = n
                .as_i64()
                .map(|x| x.unsigned_abs() <= MAX_SAFE_SEQUENCE)
                .or_else(|| n.as_u64().map(|x| x <= MAX_SAFE_SEQUENCE))
                .unwrap_or(false);
            if safe {
                Ok(())
            } else {
                Err(ProtocolError(format!(
                    "{path} must use a safe integer, not a float/large integer"
                )))
            }
        }
        Value::Array(items) => {
            for (i, item) in items.iter().enumerate() {
                validate_json_value(item, &format!("{path}[{i}]"))?;
            }
            Ok(())
        }
        Value::Object(items) => {
            for (key, item) in items {
                validate_json_value(item, &format!("{path}.{key}"))?;
            }
            Ok(())
        }
    }
}
impl SessionEvent {
    #[allow(clippy::too_many_arguments)]
    pub fn create(
        event_id: impl Into<String>,
        session_id: impl Into<String>,
        sequence: u64,
        actor_id: impl Into<String>,
        fencing_token: impl Into<String>,
        event_type: impl Into<String>,
        recorded_at: impl Into<String>,
        payload: BTreeMap<String, Value>,
        prev_hash: impl Into<String>,
    ) -> Result<Self, ProtocolError> {
        let mut event = Self {
            schema: SCHEMA_ID.into(),
            event_id: event_id.into(),
            session_id: session_id.into(),
            sequence,
            actor_id: actor_id.into(),
            fencing_token: fencing_token.into(),
            event_type: event_type.into(),
            recorded_at: recorded_at.into(),
            payload,
            prev_hash: prev_hash.into(),
            event_hash: String::new(),
        };
        event.validate_shape()?;
        event.event_hash = event.compute_hash()?;
        event.validate(None)?;
        Ok(event)
    }
    fn body_value(&self) -> Result<Value, ProtocolError> {
        let mut value = serde_json::to_value(self)
            .map_err(|e| ProtocolError(format!("serialize event: {e}")))?;
        value
            .as_object_mut()
            .ok_or_else(|| ProtocolError("event envelope must serialize to object".into()))?
            .remove("event_hash");
        Ok(value)
    }
    fn compute_hash(&self) -> Result<String, ProtocolError> {
        // serde_json::Map is key-sorted without `preserve_order`, matching Python sort_keys.
        let bytes = serde_json::to_vec(&self.body_value()?)
            .map_err(|e| ProtocolError(format!("canonical JSON: {e}")))?;
        Ok(format!("{:x}", Sha256::digest(bytes)))
    }
    fn validate_shape(&self) -> Result<(), ProtocolError> {
        if self.schema != SCHEMA_ID {
            return Err(ProtocolError(format!("schema must be {SCHEMA_ID}")));
        }
        valid_id(&self.event_id, "event_id")?;
        valid_id(&self.session_id, "session_id")?;
        valid_id(&self.actor_id, "actor_id")?;
        if self.sequence == 0 || self.sequence > MAX_SAFE_SEQUENCE {
            return Err(ProtocolError(
                "sequence must be a positive safe integer".into(),
            ));
        }
        if self.fencing_token.is_empty()
            || self.fencing_token.len() > 20
            || !self.fencing_token.bytes().all(|b| b.is_ascii_digit())
            || self.fencing_token.starts_with('0')
        {
            return Err(ProtocolError(
                "fencing_token must be canonical positive u64 decimal string".into(),
            ));
        }
        let token: u64 = self
            .fencing_token
            .parse()
            .map_err(|_| ProtocolError("fencing_token exceeds u64".into()))?;
        if token == 0 {
            return Err(ProtocolError("fencing_token must be positive u64".into()));
        }
        if !EVENT_TYPES.contains(&self.event_type.as_str()) {
            return Err(ProtocolError(format!(
                "unsupported event_type: {}",
                self.event_type
            )));
        }
        OffsetDateTime::parse(&self.recorded_at, &Rfc3339).map_err(|e| {
            ProtocolError(format!("recorded_at must be RFC3339 with timezone: {e}"))
        })?;
        for (key, value) in &self.payload {
            validate_json_value(value, &format!("payload.{key}"))?;
        }
        valid_hash(&self.prev_hash, "prev_hash")?;
        Ok(())
    }
    pub fn validate(&self, previous: Option<&SessionEvent>) -> Result<(), ProtocolError> {
        if let Some(prev) = previous {
            prev.validate(None)?;
        }
        self.validate_with_trusted_prev(previous)
    }

    /// Validate this event's own shape, canonical hash, and chain linkage against a `previous`
    /// event that has ALREADY been validated (avoids O(2N) redundant SHA-256 re-hashing when
    /// scanning contiguous chains in `EventStore::list_session` / `list_session_since`).
    pub(crate) fn validate_with_trusted_prev(
        &self,
        previous: Option<&SessionEvent>,
    ) -> Result<(), ProtocolError> {
        self.validate_shape()?;
        valid_hash(&self.event_hash, "event_hash")?;
        if self.compute_hash()? != self.event_hash {
            return Err(ProtocolError(
                "event_hash does not match canonical body".into(),
            ));
        }
        if self.sequence == 1 && self.prev_hash != GENESIS_HASH {
            return Err(ProtocolError(
                "first event must link to GENESIS_HASH".into(),
            ));
        }
        if let Some(prev) = previous {
            if self.session_id != prev.session_id {
                return Err(ProtocolError("event chain cannot cross sessions".into()));
            }
            if self.sequence != prev.sequence + 1 {
                return Err(ProtocolError("event sequence must be contiguous".into()));
            }
            if self.prev_hash != prev.event_hash {
                return Err(ProtocolError("prev_hash mismatch".into()));
            }
            let current: u64 = self
                .fencing_token
                .parse()
                .map_err(|_| ProtocolError("invalid fencing_token".into()))?;
            let old: u64 = prev
                .fencing_token
                .parse()
                .map_err(|_| ProtocolError("invalid prior fencing_token".into()))?;
            if current < old {
                return Err(ProtocolError("stale fencing_token".into()));
            }
        }
        Ok(())
    }
    fn canonical_value(&self) -> Result<Value, ProtocolError> {
        let mut object = Map::new();
        object.insert("schema".into(), Value::String(self.schema.clone()));
        object.insert("event_id".into(), Value::String(self.event_id.clone()));
        object.insert("session_id".into(), Value::String(self.session_id.clone()));
        object.insert("sequence".into(), Value::Number(self.sequence.into()));
        object.insert("actor_id".into(), Value::String(self.actor_id.clone()));
        object.insert(
            "fencing_token".into(),
            Value::String(self.fencing_token.clone()),
        );
        object.insert("event_type".into(), Value::String(self.event_type.clone()));
        object.insert(
            "recorded_at".into(),
            Value::String(self.recorded_at.clone()),
        );
        object.insert(
            "payload".into(),
            Value::Object(
                self.payload
                    .iter()
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect(),
            ),
        );
        object.insert("prev_hash".into(), Value::String(self.prev_hash.clone()));
        object.insert("event_hash".into(), Value::String(self.event_hash.clone()));
        Ok(Value::Object(object))
    }
    pub fn to_canonical_json(&self) -> Result<Vec<u8>, ProtocolError> {
        self.validate(None)?;
        serde_json::to_vec(&self.canonical_value()?)
            .map_err(|e| ProtocolError(format!("serialize event: {e}")))
    }
    pub fn parse(raw: &[u8], previous: Option<&SessionEvent>) -> Result<Self, ProtocolError> {
        let event: Self = serde_json::from_slice(raw)
            .map_err(|e| ProtocolError(format!("invalid event JSON: {e}")))?;
        event.validate(previous)?;
        Ok(event)
    }
    pub(crate) fn parse_with_trusted_prev(
        raw: &[u8],
        previous: Option<&SessionEvent>,
    ) -> Result<Self, ProtocolError> {
        let event: Self = serde_json::from_slice(raw)
            .map_err(|e| ProtocolError(format!("invalid event JSON: {e}")))?;
        event.validate_with_trusted_prev(previous)?;
        Ok(event)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const FIXTURE: &str = include_str!("../../../tests/fixtures/live_protocol/v1_chain.jsonl");
    #[test]
    fn python_fixture_chain_round_trips_byte_for_byte() {
        let mut previous: Option<SessionEvent> = None;
        for line in FIXTURE.lines() {
            let event = SessionEvent::parse(line.as_bytes(), previous.as_ref()).unwrap();
            assert_eq!(event.to_canonical_json().unwrap(), line.as_bytes());
            previous = Some(event);
        }
        assert_eq!(previous.unwrap().sequence, 2);
    }
    #[test]
    fn rejects_stale_fencing_token_and_non_safe_sequence() {
        let mut first = BTreeMap::new();
        first.insert("x".into(), Value::from(1));
        let prev = SessionEvent::create(
            "a",
            "s",
            1,
            "actor",
            "9",
            "session.created",
            "2026-11-27T03:00:00Z",
            first,
            GENESIS_HASH,
        )
        .unwrap();
        let mut body = BTreeMap::new();
        body.insert("x".into(), Value::from(2));
        let stale = SessionEvent::create(
            "b",
            "s",
            2,
            "actor",
            "8",
            "turn.started",
            "2026-11-27T03:00:01Z",
            body,
            prev.event_hash.clone(),
        )
        .unwrap();
        assert!(stale
            .validate(Some(&prev))
            .unwrap_err()
            .to_string()
            .contains("stale fencing_token"));
        assert!(SessionEvent::create(
            "c",
            "s",
            MAX_SAFE_SEQUENCE + 1,
            "actor",
            "9",
            "turn.started",
            "2026-11-27T03:00:01Z",
            BTreeMap::new(),
            prev.event_hash.clone()
        )
        .is_err());
    }
}

pub mod acp_proxy;
pub mod adapter_sdk;
pub mod adapters;
pub mod adapters_tier1;
pub mod adapters_tier2;
pub mod antigravity_native;
pub mod convergence;
pub mod coordinator;
pub mod cross_harness_gc;
pub mod file_ops;
pub mod fs_notify;
pub mod ipc;
pub mod mcp_broker;
pub mod mesh_sync;
pub mod onboarding;
pub mod registry_repair;
pub mod resources;
pub mod runtime_guards;
pub mod scheduler;
pub mod search;
pub mod service_dashboard;
pub mod storage_gc;
pub mod store;
pub mod time_util;
pub mod vault;
pub mod vfs;
pub mod vfs_server;
pub mod watchdog;
pub mod watcher;
pub use store::{EventDraft, EventStore, StoreError};
