//! Deterministic RFC3339 & millisecond timestamp helpers without extra crate bloat.
use crate::ProtocolError;
use std::time::{SystemTime, UNIX_EPOCH};
use time::{format_description::well_known::Rfc3339, OffsetDateTime};

/// Current wall-clock time in Unix milliseconds.
pub fn now_epoch_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Format Unix epoch milliseconds into canonical UTC RFC3339 (`YYYY-MM-DDTHH:MM:SS.mmmZ`).
pub fn epoch_ms_to_rfc3339(epoch_ms: i64) -> Result<String, ProtocolError> {
    let nanos = (epoch_ms as i128) * 1_000_000;
    let dt = OffsetDateTime::from_unix_timestamp_nanos(nanos)
        .map_err(|e| ProtocolError(format!("timestamp out of range: {e}")))?;
    Ok(format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}Z",
        dt.year(),
        dt.month() as u8,
        dt.day(),
        dt.hour(),
        dt.minute(),
        dt.second(),
        dt.millisecond()
    ))
}

/// Current wall-clock time formatted as canonical UTC RFC3339.
pub fn now_rfc3339_utc() -> String {
    epoch_ms_to_rfc3339(now_epoch_ms()).unwrap_or_else(|_| "1970-01-01T00:00:00.000Z".into())
}

/// Parse an RFC3339 string into Unix epoch milliseconds.
pub fn rfc3339_to_epoch_ms(value: &str) -> Result<i64, ProtocolError> {
    let dt = OffsetDateTime::parse(value, &Rfc3339)
        .map_err(|e| ProtocolError(format!("invalid RFC3339 timestamp: {e}")))?;
    Ok((dt.unix_timestamp_nanos() / 1_000_000) as i64)
}
