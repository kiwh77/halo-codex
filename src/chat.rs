//! Conversation transport: open the Codex upstream (WebSocket or HTTP SSE),
//! feed decoded events into the pure [stream] translator and finish the
//! client stream.
//!
//! Responsibilities are deliberately narrow:
//! - request boundary checks happen before any upstream I/O;
//! - translation, limits and end decisions live in [stream];
//! - `data: [DONE]` is written only here and only after a successful finish;
//!   every abnormal path returns an error and leaves the stream without [DONE].

use super::{
    auth,
    client::{self, Surface},
    codes, config, diagnostics, errors, recovery, request,
    stream::{self, Finish, Limits, Sink, Translator},
};
use agent2api_wasm_sdk::{
    self as sdk, http, json, sse::SseDecoder, websocket::WebSocket, Error, Result, Value,
};

const ERROR_BODY_LIMIT: usize = 1024 * 1024;
const ERROR_TEXT_CHARS: usize = 16 * 1024;

/// Production sink: the host chat stream.
struct HostSink;

impl Sink for HostSink {
    fn head(&mut self) -> Result<()> {
        sdk::stream_head(200)
    }
    fn event(&mut self, frame: &Value) -> Result<()> {
        sdk::stream_event(frame)
    }
}

fn session_key(body: &Value, params: &Value) -> String {
    body["prompt_cache_key"]
        .as_str()
        .or_else(|| params["session"].as_str())
        .filter(|s| !s.is_empty() && s.len() <= 512 && s.bytes().all(|v| v.is_ascii_graphic()))
        .map(str::to_owned)
        .unwrap_or_default()
}

fn chat_headers(secret: &Value, request_id: &str, websocket: bool) -> Result<Value> {
    let mut headers = client::headers(client::login(secret)?, Surface::Chat)?;
    headers["session-id"] = json!(request_id);
    headers["thread-id"] = json!(request_id);
    headers["x-client-request-id"] = json!(request_id);
    headers["OpenAI-Beta"] = json!(if websocket {
        "responses_websockets=2026-02-06"
    } else {
        "responses=experimental"
    });
    Ok(headers)
}

/// Rejects oversized bodies with 413 before any upstream I/O.
fn check_request_size(body: &Value, limits: &Limits) -> Result<()> {
    if http::json_exceeds(body, limits.max_request_bytes)? {
        return Err(Error::http(
            413,
            format!(
                "请求正文超过插件上限 {} MiB",
                limits.max_request_bytes / 1024 / 1024
            ),
        )
        .with_code(codes::RESOURCE_LIMIT));
    }
    Ok(())
}

fn decode(data: &str) -> Result<Value> {
    serde_json::from_str(data)
        .map_err(|_| Error::http(502, "Halo Codex 返回无效事件").with_code(codes::INVALID_EVENT))
}

#[derive(Default)]
enum Signal {
    #[default]
    None,
    Rejected,
    Cut,
}

pub fn forward(body: Value, params: &Value, secret: &Value) -> Result<()> {
    let limits = Limits::DEFAULT;
    let started_at = sdk::now();
    let session = session_key(&body, params);
    let request_id = if session.is_empty() {
        client::random_id(18)?
    } else {
        session.clone()
    };
    let model = body["model"].as_str().unwrap_or_default().to_string();
    let websocket = config::transport()? != config::TRANSPORT_HTTP;
    let mut diag = diagnostics::Record {
        request_id: request_id.clone(),
        model: model.clone(),
        transport: if websocket { "websocket" } else { "http-sse" }.into(),
        started_at,
        ..diagnostics::Record::default()
    };

    let mut translator =
        Translator::new(&model, format!("chatcmpl-{request_id}"), HostSink, &limits);
    let result = (|| {
        check_request_size(&body, &limits)?;
        let mut outbound = request::request(&body, &session, websocket)?;
        diag.request_bytes = outbound.to_string().len();
        let cap = config::max_stream_continues();
        if cap > 0 {
            translator.recovery = recovery::Recovery::for_request(&body, &outbound);
        }
        drop(body);
        let mut refreshed = None;
        let mut recovering = false;
        loop {
            let headers =
                chat_headers(refreshed.as_ref().unwrap_or(secret), &request_id, websocket)?;
            if recovering {
                if translator.started {
                    translator.recovery.continues += 1;
                } else {
                    diag.restarts += 1;
                }
            }
            let mut signal = Signal::None;
            diag.attempts += 1;
            let result = if websocket {
                forward_ws(&outbound, headers, &mut translator, &limits, &mut signal)
            } else {
                forward_http(&outbound, headers, &mut translator, &limits, &mut signal)
            };
            match signal {
                Signal::Rejected if diag.attempts == 1 => {
                    refreshed = Some(auth::after_rejection(secret)?);
                    continue;
                }
                Signal::Cut => translator.flush_resume(sdk::now())?,
                _ => return result,
            }
            let attempt = diag.attempts - 1;
            let wait = 250u64 << attempt.min(3);
            if attempt >= cap {
                diag.recovery_stop = "limit";
                return result;
            }
            if sdk::now()
                .saturating_sub(started_at)
                .saturating_add(wait as i64)
                >= recovery::BUDGET_MS
            {
                diag.recovery_stop = "budget";
                return result;
            }
            if !translator
                .recovery
                .prepare(&mut outbound, translator.started)
            {
                diag.recovery_stop = if translator.recovery.stalled >= 2 {
                    "stalled"
                } else {
                    "ineligible"
                };
                return result;
            }
            let limit = limits
                .max_request_bytes
                .min(diag.request_bytes + recovery::MAX_GROWTH);
            if http::json_exceeds(&outbound, limit)? {
                diag.recovery_stop = "size";
                return Err(recovery::Recovery::partial("Codex 续写请求超过大小上限"));
            }
            recovering = true;
            sdk::sleep(wait)?;
            diag.recovery_waits_ms += wait;
            if sdk::now().saturating_sub(started_at) >= recovery::BUDGET_MS {
                diag.recovery_stop = "budget";
                return result;
            }
        }
    })();

    let now = sdk::now();
    diag.elapsed_ms = now.saturating_sub(started_at);
    diag.first_output_ms = translator
        .first_output_at
        .map(|at| at.saturating_sub(started_at));
    diag.continues = translator.recovery.continues;
    diag.stalled_continues = translator.recovery.stalled;
    diag.resume_dropped_bytes = translator.recovery.dropped();
    diag.events = translator.events;
    diag.output_bytes = translator.output_bytes;
    diag.tool_calls = translator.tool_calls();
    diag.usage_missing = !translator.usage_seen;
    match result {
        Ok(finish) => {
            diag.outcome = diagnostics::OUTCOME_FINISHED.into();
            diag.end_reason = finish.as_str().into();
            diag.status = Some(200);
            diagnostics::emit_wire(&diag);
            let result = sdk::stream_bytes(b"data: [DONE]\n\n");
            if let Err(error) = &result {
                diag.outcome = diagnostics::OUTCOME_PARTIAL.into();
                diag.status = error.status;
                diag.end_reason = "downstream_closed".into();
            }
            diagnostics::record(&diag);
            result
        }
        Err(error) => {
            diag.outcome = diagnostics::outcome_for(translator.started).into();
            diag.end_reason = error.code.clone().unwrap_or_else(|| "error".into());
            diag.category = codes::category(&diag.end_reason).into();
            diag.status = error.status;
            diagnostics::record(&diag);
            // Preserve the original cause in diagnostics. Once the client
            // has a prefix, a transport failure must not restart the turn.
            if translator.started
                && error.status != Some(499)
                && (matches!(
                    error.code.as_deref(),
                    Some(codes::WS_CLOSED | codes::HTTP_CLOSED)
                ) || recovery::resumable(&error))
            {
                return Err(recovery::Recovery::partial(&format!(
                    "Codex 已输出部分正文后断流（续写 {} 次）：{}",
                    diag.continues, error.message
                )));
            }
            Err(error)
        }
    }
}

fn read_error(signal: &mut Signal, error: Error) -> Error {
    if recovery::resumable(&error) {
        *signal = Signal::Cut;
    }
    error
}

fn forward_ws(
    outbound: &Value,
    headers: Value,
    translator: &mut Translator<'_, HostSink>,
    limits: &Limits,
    signal: &mut Signal,
) -> Result<Finish> {
    let socket = WebSocket::open(client::RESPONSES_WS_URL, headers, &[]).map_err(|e| {
        if e.status == Some(401) {
            *signal = Signal::Rejected;
            client::login_required()
        } else {
            e
        }
    })?;
    socket.send_text(&outbound.to_string())?;
    stream::drive(translator, limits, sdk::now, || {
        let frame = socket.read().map_err(|e| read_error(signal, e))?;
        if frame["type"] != "text" {
            if frame["type"] == "close"
                && matches!(
                    frame["code"].as_u64(),
                    None | Some(1001 | 1006 | 1011 | 1012)
                )
            {
                *signal = Signal::Cut;
            }
            return Err(Error::http(502, "Halo Codex 在完成前关闭").with_code(codes::WS_CLOSED));
        }
        decode(frame["data"].as_str().unwrap_or_default())
    })
}

fn http_closed() -> Error {
    Error::http(502, "Codex HTTP 流提前中断").with_code(codes::HTTP_CLOSED)
}

/// Classifies a non-stream HTTP answer (error status, JSON or HTML body).
fn http_error(status: u16, bytes: &[u8]) -> Error {
    let value = serde_json::from_slice::<Value>(bytes).unwrap_or_else(|_| {
        json!(String::from_utf8_lossy(bytes)
            .chars()
            .take(ERROR_TEXT_CHARS)
            .collect::<String>())
    });
    let class = errors::classify(status, &value);
    Error::http(
        class["status"].as_u64().unwrap_or(status as u64) as u16,
        class["message"].as_str().unwrap_or("Codex HTTP 请求失败"),
    )
    .with_code(codes::HTTP_ERROR)
    .with_reset(class["reset_at"].as_i64())
}

fn forward_http(
    outbound: &Value,
    mut headers: Value,
    translator: &mut Translator<'_, HostSink>,
    limits: &Limits,
    signal: &mut Signal,
) -> Result<Finish> {
    headers["Content-Type"] = json!("application/json");
    headers["Accept"] = json!("text/event-stream");
    headers["Cache-Control"] = json!("no-cache");
    let mut response = http::open("POST", client::RESPONSES_URL, headers, Some(outbound))?;
    let status = response.status;
    if status == 401 {
        *signal = Signal::Rejected;
        return Err(client::login_required());
    }
    let content_type = response.headers["content-type"]
        .as_str()
        .or_else(|| response.headers["Content-Type"].as_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if !(200..300).contains(&status)
        || content_type.contains("application/json")
        || content_type.contains("text/html")
    {
        return Err(http_error(status, &response.bytes(ERROR_BODY_LIMIT)?));
    }

    let mut decoder = SseDecoder::default();
    let mut pending = std::collections::VecDeque::<String>::new();
    stream::drive(translator, limits, sdk::now, || loop {
        if let Some(data) = pending.pop_front() {
            if data.as_str() == "[DONE]" {
                return Err(http_closed());
            }
            return decode(&data);
        }
        match response.read().map_err(|e| read_error(signal, e))? {
            Some(bytes) => pending.extend(decoder.push(&bytes)?),
            None => {
                *signal = Signal::Cut;
                return Err(http_closed());
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_key_prefers_prompt_cache_key_and_rejects_unsafe_values() {
        let params = json!({"session":"from-host"});
        assert_eq!(
            session_key(&json!({"prompt_cache_key":"k1"}), &params),
            "k1"
        );
        assert_eq!(session_key(&json!({}), &params), "from-host");
        assert_eq!(
            session_key(&json!({"prompt_cache_key":"has space"}), &json!({})),
            ""
        );
        assert_eq!(
            session_key(&json!({"prompt_cache_key":"x".repeat(513)}), &json!({})),
            ""
        );
    }

    #[test]
    fn http_error_classifies_body_and_keeps_plugin_code() {
        let error = http_error(
            429,
            br#"{"error":{"code":"rate_limit_exceeded","message":"slow"}}"#,
        );
        assert_eq!(error.status, Some(429));
        assert_eq!(error.code.as_deref(), Some(codes::HTTP_ERROR));
        let error = http_error(502, b"<html>bad gateway</html>");
        assert_eq!(error.code.as_deref(), Some(codes::HTTP_ERROR));
    }
}
