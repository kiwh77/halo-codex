//! Generation-level recovery adapted from halo-cursor's recovery and resume
//! policy. Only the network reader can classify a transport interruption.
use super::codes;
use agent2api_wasm_sdk::{json, Error, Result, Value};

pub const BUDGET_MS: i64 = 600_000;
pub const MAX_GROWTH: usize = 256 * 1024;
const WINDOW: usize = 400;
const HOLD_MS: i64 = 1_500;

pub fn resumable(error: &Error) -> bool {
    if matches!(error.status, Some(400..=407 | 409..=499))
        || matches!(error.code.as_deref(), Some("cancelled" | "canceled"))
    {
        return false;
    }
    let msg = error.message.to_ascii_lowercase();
    [
        "peer closed",
        "error decoding response body",
        "incomplete chunked",
        "connection reset",
        "connection interrupted",
        "tls close_notify",
        "unexpected eof",
    ]
    .iter()
    .any(|s| msg.contains(s))
        || (error.code.as_deref() == Some("timeout") && msg.contains("脚本上游响应空闲超时"))
}

// A partial match can still be unique text. Only discard a complete suffix,
// even if the upstream terminates while the filter is undecided.
#[derive(Default)]
struct Filter {
    tail: String,
    pending: String,
    since: Option<i64>,
    dropped: usize,
}

impl Filter {
    fn push(&mut self, text: &str, now: i64, flush: bool) -> String {
        if self.tail.is_empty() {
            return text.to_owned();
        }
        let started = *self.since.get_or_insert(now);
        self.pending.push_str(text);
        let mut cut = 0;
        for (start, _) in self.tail.char_indices() {
            let suffix = &self.tail[start..];
            if suffix.len() < 8 || suffix.chars().take(3).count() < 3 {
                break;
            }
            if self.pending.starts_with(suffix) {
                cut = suffix.len();
                break;
            }
            if !flush && now.saturating_sub(started) < HOLD_MS && suffix.starts_with(&self.pending)
            {
                return String::new();
            }
        }
        self.dropped += cut;
        self.tail.clear();
        self.pending.drain(..cut);
        std::mem::take(&mut self.pending)
    }
}

#[derive(Default)]
pub struct Recovery {
    eligible: bool,
    text: String,
    checkpoint: usize,
    progress: bool,
    filter: Filter,
    pub continues: u8,
    pub stalled: u8,
}

impl Recovery {
    pub fn for_request(body: &Value, outbound: &Value) -> Self {
        let plain = body["messages"].as_array().is_some_and(|messages| {
            !messages.is_empty()
                && messages.iter().all(|m| {
                    matches!(
                        m["role"].as_str(),
                        Some("user" | "assistant" | "system" | "developer")
                    ) && m["content"].is_string()
                        && m["tool_calls"].is_null()
                        && m["function_call"].is_null()
                })
        });
        let eligible = plain
            && [
                "input",
                "tools",
                "functions",
                "tool_choice",
                "response_format",
                "text",
                "audio",
                "modalities",
                "stop",
                "max_tokens",
                "max_completion_tokens",
                "max_output_tokens",
            ]
            .iter()
            .all(|k| body[*k].is_null())
            && outbound["tools"].is_null()
            && outbound["text"]["format"].is_null();
        Self {
            eligible,
            ..Self::default()
        }
    }

    pub fn dropped(&self) -> usize {
        self.filter.dropped
    }

    pub fn observe(&mut self, kind: &str, event: &Value) -> Result<()> {
        if !self.eligible && self.continues == 0 {
            return Ok(());
        }
        match kind {
            "response.created"
            | "response.in_progress"
            | "response.queued"
            | "response.output_text.delta"
            | "response.completed"
            | "response.incomplete" => (),
            // Never continue past an already complete text item.
            "response.output_text.done"
            | "response.content_part.done"
            | "response.output_item.done"
                if kind == "response.output_text.done"
                    || event["part"]["type"] == "output_text"
                    || event["item"]["type"] == "message" =>
            {
                self.eligible = false
            }
            "response.content_part.added" if event["part"]["type"] == "output_text" => (),
            "response.output_item.added" if event["item"]["type"] == "message" => (),
            "response.output_item.added" | "response.output_item.done"
                if event["item"]["type"] == "reasoning" => {}
            _ if self.continues > 0 => return Err(Self::partial("续写出现非纯文本事件")),
            _ => self.eligible = false,
        }
        Ok(())
    }

    pub fn partial(message: &str) -> Error {
        Error::http(502, message).with_code(codes::PARTIAL_STREAM)
    }

    pub fn delta(&mut self, text: &str, now: i64, flush: bool) -> String {
        let next = self.filter.push(text, now, flush);
        self.progress |= !next.trim().is_empty();
        if self.eligible {
            if self.text.len() + next.len() <= MAX_GROWTH {
                self.text.push_str(&next);
            } else {
                self.eligible = false;
            }
        }
        next
    }

    pub fn progressed(&self) -> bool {
        self.progress
    }

    pub fn prepare(&mut self, outbound: &mut Value, started: bool) -> bool {
        if !self.eligible {
            return false;
        }
        if !started {
            return true;
        }
        if self.text.trim().is_empty() {
            return false;
        }
        if self.continues > 0 && !self.progressed() {
            self.stalled += 1;
            if self.stalled >= 2 {
                return false;
            }
        } else {
            self.stalled = 0;
        }
        let Some(input) = outbound["input"].as_array_mut() else {
            return false;
        };
        let new = &self.text[self.checkpoint..];
        if !new.is_empty() {
            input.push(json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":new}]}));
            input.push(json!({"type":"message","role":"user","content":[{"type":"input_text","text":"请从断点处继续输出，不要重复已经写过的内容。"}]}));
        }
        self.checkpoint = self.text.len();
        self.progress = false;
        let mut start = self.text.len().saturating_sub(WINDOW);
        while !self.text.is_char_boundary(start) {
            start += 1;
        }
        self.filter.tail = self.text[start..].to_owned();
        self.filter.since = None;
        true
    }
}
