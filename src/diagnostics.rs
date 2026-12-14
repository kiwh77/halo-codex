//! Per-request diagnostics. No secrets, prompts or output text are recorded:
//! only ids, timings, sizes and the end reason.
//!
//! Each finished stream writes one SSE comment line
//! `: halo-codex-diagnostics {json}` right before `data: [DONE]` (comments are
//! ignored by OpenAI clients) and every request, successful or not, is kept in
//! a small session ring readable through admin action `diagnostics.recent`.
//! Diagnostics are best-effort: every write failure is swallowed.

use agent2api_wasm_sdk::{self as sdk, json, Value};

pub const RING_ID: &str = "diagnostics.recent";
pub const RING_CAPACITY: usize = 20;
pub const RING_TTL_MS: i64 = 24 * 60 * 60 * 1000;
pub const WIRE_PREFIX: &str = ": halo-codex-diagnostics ";

pub const OUTCOME_FINISHED: &str = "finished";
/// Failed before the client stream started: the host may retry another account.
pub const OUTCOME_REJECTED: &str = "rejected";
/// Failed after output was streamed: the client saw a truncated stream without [DONE].
pub const OUTCOME_PARTIAL: &str = "partial";

pub fn outcome_for(head_sent: bool) -> &'static str {
    if head_sent {
        OUTCOME_PARTIAL
    } else {
        OUTCOME_REJECTED
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Record {
    pub request_id: String,
    pub model: String,
    pub transport: String,
    pub request_bytes: usize,
    pub started_at: i64,
    pub first_output_ms: Option<i64>,
    pub elapsed_ms: i64,
    pub continues: u8,
    pub restarts: u8,
    pub stalled_continues: u8,
    pub resume_dropped_bytes: usize,
    pub recovery_waits_ms: u64,
    pub recovery_stop: &'static str,
    pub attempts: u8,
    pub events: u64,
    pub output_bytes: usize,
    pub tool_calls: usize,
    pub usage_missing: bool,
    pub outcome: String,
    /// `finish_reason` on success, otherwise the error code.
    pub end_reason: String,
    /// [codes::category] of the error code; empty on success.
    pub category: String,
    pub status: Option<u16>,
}

impl Record {
    pub fn as_json(&self) -> Value {
        json!({
            "request_id": self.request_id,
            "model": self.model,
            "transport": self.transport,
            "request_bytes": self.request_bytes,
            "started_at": self.started_at,
            "first_output_ms": self.first_output_ms,
            "elapsed_ms": self.elapsed_ms,
            "continuation": self.continues > 0,
            "continues": self.continues,
            "restarts": self.restarts,
            "stalled_continues": self.stalled_continues,
            "resume_dropped_bytes": self.resume_dropped_bytes,
            "recovery_waits_ms": self.recovery_waits_ms,
            "recovery_stop": self.recovery_stop,
            "attempts": self.attempts,
            "events": self.events,
            "output_bytes": self.output_bytes,
            "tool_calls": self.tool_calls,
            "usage_missing": self.usage_missing,
            "outcome": self.outcome,
            "end_reason": self.end_reason,
            "category": self.category,
            "status": self.status,
        })
    }

    pub fn wire(&self) -> String {
        format!("{WIRE_PREFIX}{}\n\n", self.as_json())
    }
}

/// Appends `record` to `ring`, keeping the newest `RING_CAPACITY` entries (pure).
pub fn push(ring: &Value, record: &Record) -> Value {
    let mut items = ring.as_array().cloned().unwrap_or_default();
    items.push(record.as_json());
    let excess = items.len().saturating_sub(RING_CAPACITY);
    Value::Array(items.split_off(excess))
}

pub fn emit_wire(record: &Record) {
    let _ = sdk::stream_bytes(record.wire().as_bytes());
}

pub fn record(record: &Record) {
    let ring = sdk::session_get(RING_ID).unwrap_or(Value::Null);
    let _ = sdk::session_put(RING_ID, push(&ring, record), RING_TTL_MS);
}

pub fn recent() -> Value {
    let ring = sdk::session_get(RING_ID).unwrap_or(Value::Null);
    json!({ "records": ring.as_array().cloned().unwrap_or_default() })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ring_keeps_newest_records() {
        let mut ring = Value::Null;
        for i in 0..RING_CAPACITY + 5 {
            let record = Record {
                request_id: format!("r{i}"),
                ..Record::default()
            };
            ring = push(&ring, &record);
        }
        let items = ring.as_array().unwrap();
        assert_eq!(items.len(), RING_CAPACITY);
        assert_eq!(items[0]["request_id"], "r5");
        assert_eq!(
            items[RING_CAPACITY - 1]["request_id"],
            format!("r{}", RING_CAPACITY + 4)
        );
    }

    #[test]
    fn wire_is_a_single_sse_comment() {
        let record = Record {
            request_id: "r".into(),
            outcome: OUTCOME_FINISHED.into(),
            end_reason: "stop".into(),
            ..Record::default()
        };
        let wire = record.wire();
        assert!(wire.starts_with(WIRE_PREFIX));
        assert!(wire.ends_with("\n\n"));
        assert_eq!(wire.trim_end().lines().count(), 1);
        assert_eq!(outcome_for(false), OUTCOME_REJECTED);
        assert_eq!(outcome_for(true), OUTCOME_PARTIAL);
    }
}
