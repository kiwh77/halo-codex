//! Codex Responses events -> OpenAI chat.completion.chunk frames.
//!
//! Pure state machine: it never touches the host directly. Output goes through
//! a [Sink] (the host stream in production, a recorder in tests) and the read
//! loop in [drive] takes the clock and the event source as arguments, so the
//! whole translation and its limits are unit-tested without a WASM host.
//!
//! Invariant: `data: [DONE]` is never written here. Only `chat::forward`
//! writes it, and only after [drive] returned a [Finish].

use super::{codes, errors, recovery::Recovery};
use agent2api_wasm_sdk::{json, Error, Result, Value};
use std::collections::BTreeMap;

/// Destination of translated frames.
pub trait Sink {
    /// Commit HTTP 200 + SSE headers. Called at most once, right before the first frame.
    fn head(&mut self) -> Result<()>;
    fn event(&mut self, frame: &Value) -> Result<()>;
}

/// Per-request resource limits enforced inside the plugin.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// Serialized inbound body ceiling, checked before any upstream I/O.
    pub max_request_bytes: usize,
    /// Accumulated text/reasoning/tool-argument bytes forwarded to the client.
    pub max_output_bytes: usize,
    /// Wall-clock ceiling for one upstream stream, checked after every event.
    pub max_stream_ms: i64,
}

impl Limits {
    pub const DEFAULT: Self = Self {
        max_request_bytes: 16 * 1024 * 1024,
        max_output_bytes: 8 * 1024 * 1024,
        max_stream_ms: 60 * 60 * 1000,
    };
}

/// OpenAI `finish_reason` of a successfully completed response.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Finish {
    Stop,
    ToolCalls,
    Length,
    ContentFilter,
}

impl Finish {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Stop => "stop",
            Self::ToolCalls => "tool_calls",
            Self::Length => "length",
            Self::ContentFilter => "content_filter",
        }
    }
}

struct Tool {
    index: usize,
    saw_delta: bool,
}

fn string(value: &Value) -> &str {
    value.as_str().unwrap_or_default()
}

fn invalid_event() -> Error {
    Error::http(502, "Halo Codex 返回无效事件").with_code(codes::INVALID_EVENT)
}

/// Translation state for one upstream response.
pub struct Translator<'a, S: Sink> {
    model: &'a str,
    id: String,
    tools: BTreeMap<u64, Tool>,
    max_output_bytes: usize,
    started_at: Option<i64>,
    pub recovery: Recovery,
    pub sink: S,
    /// Whether the client-visible stream (HTTP head + role chunk) has started.
    pub started: bool,
    /// Host clock when the client-visible stream started.
    pub first_output_at: Option<i64>,
    /// Valid upstream events handled.
    pub events: u64,
    /// Text, reasoning and tool-argument bytes forwarded.
    pub output_bytes: usize,
    /// Whether the terminal event carried usage.
    pub usage_seen: bool,
}

impl<'a, S: Sink> Translator<'a, S> {
    pub fn new(model: &'a str, id: String, sink: S, limits: &Limits) -> Self {
        Self {
            model,
            id,
            tools: BTreeMap::new(),
            max_output_bytes: limits.max_output_bytes,
            started_at: None,
            recovery: Recovery::default(),
            sink,
            started: false,
            first_output_at: None,
            events: 0,
            output_bytes: 0,
            usage_seen: false,
        }
    }

    pub fn tool_calls(&self) -> usize {
        self.tools.len()
    }

    fn count(&mut self, text: &str) -> Result<()> {
        self.output_bytes = self.output_bytes.saturating_add(text.len());
        if self.output_bytes > self.max_output_bytes {
            return Err(
                Error::http(502, "Halo Codex 输出超过插件上限").with_code(codes::RESOURCE_LIMIT)
            );
        }
        Ok(())
    }

    fn emit(&mut self, delta: Value, finish: Value, usage: Option<Value>, now: i64) -> Result<()> {
        if !self.started {
            self.sink.head()?;
            self.started = true;
            self.first_output_at = Some(now);
            self.emit_chunk(json!({"role":"assistant"}), Value::Null, None, now)?;
        }
        self.emit_chunk(delta, finish, usage, now)
    }

    fn emit_chunk(
        &mut self,
        delta: Value,
        finish: Value,
        usage: Option<Value>,
        now: i64,
    ) -> Result<()> {
        let mut frame = json!({"id":self.id,"object":"chat.completion.chunk","model":self.model,
            "created":now / 1000,"choices":[{"index":0,"delta":delta,"finish_reason":finish}]});
        if let Some(value) = usage {
            frame["usage"] = value;
        }
        self.sink.event(&frame)
    }

    fn tool(&mut self, event: &Value, declaration: bool, now: i64) -> Result<()> {
        let key = event["output_index"].as_u64().unwrap_or(0);
        if declaration {
            let item = &event["item"];
            let kind = string(&item["type"]);
            if !matches!(kind, "function_call" | "custom_tool_call")
                || self.tools.contains_key(&key)
            {
                return Ok(());
            }
            let index = self.tools.len();
            self.tools.insert(
                key,
                Tool {
                    index,
                    saw_delta: false,
                },
            );
            self.count(string(&item["name"]))?;
            return self.emit(
                json!({"tool_calls":[{"index":index,"id":item["call_id"],"type":"function",
                "function":{"name":item["name"],"arguments":""}}]}),
                Value::Null,
                None,
                now,
            );
        }
        let Some(tool) = self.tools.get_mut(&key) else {
            if string(&event["type"]) != "response.output_item.done" {
                return Err(Error::http(502, "Halo Codex 工具调用事件顺序无效")
                    .with_code(codes::TOOL_SEQUENCE));
            }
            if !matches!(
                string(&event["item"]["type"]),
                "function_call" | "custom_tool_call"
            ) {
                return Ok(());
            }
            self.tool(event, true, now)?;
            if !self.tools.contains_key(&key) {
                return Err(
                    Error::http(502, "Halo Codex 工具调用事件无效").with_code(codes::TOOL_SEQUENCE)
                );
            }
            return self.tool(event, false, now);
        };
        let item = &event["item"];
        let args = if let Some(delta) = event["delta"].as_str() {
            tool.saw_delta = true;
            delta
        } else if !tool.saw_delta {
            tool.saw_delta = true;
            item["arguments"]
                .as_str()
                .or_else(|| item["input"].as_str())
                .unwrap_or("")
        } else {
            ""
        };
        let index = tool.index;
        if !args.is_empty() {
            self.count(args)?;
            self.emit(
                json!({"tool_calls":[{"index":index,"function":{"arguments":args}}]}),
                Value::Null,
                None,
                now,
            )?;
        }
        Ok(())
    }

    fn deliver_text(&mut self, text: &str, now: i64, flush: bool) -> Result<()> {
        let next = self.recovery.delta(text, now, flush);
        if !next.is_empty() {
            self.count(&next)?;
            self.emit(json!({"content":next}), Value::Null, None, now)?;
        }
        Ok(())
    }

    pub fn flush_resume(&mut self, now: i64) -> Result<()> {
        self.deliver_text("", now, true)
    }

    /// Handles one upstream event. Returns the finish reason once the response completed.
    pub fn handle(&mut self, event: &Value, now: i64) -> Result<Option<Finish>> {
        if !event.is_object() {
            return Err(invalid_event());
        }
        let kind = string(&event["type"]);
        if kind.is_empty() {
            return Err(invalid_event());
        }
        self.events += 1;
        if matches!(kind, "error" | "response.failed") {
            return Err(upstream_error(event));
        }
        self.recovery.observe(kind, event)?;
        match kind {
            "response.output_text.delta" | "response.refusal.delta" => {
                self.deliver_text(string(&event["delta"]), now, false)?;
            }
            "response.reasoning_summary_text.delta" => {
                self.count(string(&event["delta"]))?;
                self.emit(
                    json!({"reasoning_content":event["delta"]}),
                    Value::Null,
                    None,
                    now,
                )?;
            }
            "response.output_item.added" => self.tool(event, true, now)?,
            "response.output_item.done"
            | "response.function_call_arguments.delta"
            | "response.custom_tool_call_input.delta" => self.tool(event, false, now)?,
            "response.completed" | "response.incomplete" => {
                self.flush_resume(now)?;
                if self.recovery.continues > 0 && !self.recovery.progressed() {
                    return Err(Recovery::partial("Codex 续写没有新增正文"));
                }
                let finish = if kind == "response.incomplete" {
                    match string(&event["response"]["incomplete_details"]["reason"]) {
                        "max_output_tokens" => Finish::Length,
                        "content_filter" => Finish::ContentFilter,
                        _ => {
                            return Err(Error::http(502, "Halo Codex 响应未完成")
                                .with_code(codes::INCOMPLETE))
                        }
                    }
                } else if self.tools.is_empty() {
                    Finish::Stop
                } else {
                    Finish::ToolCalls
                };
                let usage = usage(&event["response"]["usage"]);
                self.usage_seen = usage.is_some() && self.recovery.continues == 0;
                self.emit(json!({}), json!(finish.as_str()), usage, now)?;
                return Ok(Some(finish));
            }
            _ => {}
        }
        Ok(None)
    }
}

fn usage(u: &Value) -> Option<Value> {
    u.is_object().then(|| {
        json!({"prompt_tokens":u["input_tokens"],"completion_tokens":u["output_tokens"],
        "total_tokens":u["total_tokens"],"prompt_tokens_details":{"cached_tokens":u["input_tokens_details"]["cached_tokens"]}})
    })
}

/// Maps an in-stream `error` / `response.failed` event to a classified host error.
pub fn upstream_error(event: &Value) -> Error {
    let err = event
        .get("error")
        .filter(|value| !value.is_null())
        .or_else(|| {
            event
                .pointer("/response/error")
                .filter(|value| !value.is_null())
        })
        .unwrap_or(event);
    let status = event["status"]
        .as_u64()
        .filter(|s| (400..600).contains(s))
        .unwrap_or(502) as u16;
    let class = errors::classify(status, err);
    if class["kind"] == "token_expired" {
        return Error::http(401, "Codex 登录已失效，请重新授权").with_code(codes::LOGIN_REQUIRED);
    }
    Error::http(
        class["status"].as_u64().unwrap_or(status as u64) as u16,
        class["message"].as_str().unwrap_or("Halo Codex 请求失败"),
    )
    .with_code(err["code"].as_str().unwrap_or(codes::UPSTREAM_EVENT_ERROR))
    .with_reset(class["reset_at"].as_i64())
}

/// Single read loop shared by both transports. `next` yields decoded upstream
/// events and returns the transport-specific error when the upstream closes
/// before a terminal event; `now` is the clock.
pub fn drive<S: Sink>(
    translator: &mut Translator<'_, S>,
    limits: &Limits,
    now: impl Fn() -> i64,
    mut next: impl FnMut() -> Result<Value>,
) -> Result<Finish> {
    let started_at = *translator.started_at.get_or_insert_with(&now);
    loop {
        let event = next()?;
        let at = now();
        if at.saturating_sub(started_at) > limits.max_stream_ms {
            return Err(Error::http(504, "Halo Codex 响应超过插件时长上限")
                .with_code(codes::STREAM_DEADLINE));
        }
        if let Some(finish) = translator.handle(&event, at)? {
            return Ok(finish);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    pub struct Recorder {
        pub heads: usize,
        pub chunks: Vec<Value>,
    }

    impl Sink for Recorder {
        fn head(&mut self) -> Result<()> {
            self.heads += 1;
            Ok(())
        }
        fn event(&mut self, frame: &Value) -> Result<()> {
            self.chunks.push(frame.clone());
            Ok(())
        }
    }

    fn stream() -> Translator<'static, Recorder> {
        Translator::new(
            "test-model",
            "test-id".into(),
            Recorder::default(),
            &Limits::DEFAULT,
        )
    }

    fn handle(stream: &mut Translator<'_, Recorder>, event: Value) -> Result<Option<Finish>> {
        stream.handle(&event, 1_000)
    }

    fn choice(stream: &Translator<'_, Recorder>, index: usize) -> Value {
        stream.sink.chunks[index]["choices"][0].clone()
    }

    #[test]
    fn rejects_malformed_and_out_of_order_events() {
        for event in [Value::Null, json!([]), json!({}), json!({"type":1})] {
            let error = handle(&mut stream(), event).unwrap_err();
            assert_eq!(error.status, Some(502));
            assert_eq!(error.code.as_deref(), Some(codes::INVALID_EVENT));
        }
        let error = handle(
            &mut stream(),
            json!({"type":"response.function_call_arguments.delta","output_index":3,"delta":"{}"}),
        )
        .unwrap_err();
        assert_eq!(error.status, Some(502));
        assert_eq!(error.code.as_deref(), Some(codes::TOOL_SEQUENCE));
    }

    #[test]
    fn ignores_non_tool_output_item_done() {
        for item_type in ["message", "reasoning"] {
            let mut stream = stream();
            let event = json!({"type":"response.output_item.done","output_index":0,"item":{"type":item_type}});
            assert_eq!(handle(&mut stream, event).unwrap(), None);
            assert!(stream.sink.chunks.is_empty());
            assert_eq!(stream.sink.heads, 0);
            assert_eq!(stream.tool_calls(), 0);
        }
    }

    #[test]
    fn emits_tool_arguments_when_done_precedes_added() {
        let mut stream = stream();
        let done = json!({
            "type":"response.output_item.done",
            "output_index":1,
            "item":{"type":"function_call","call_id":"call-1","name":"lookup","arguments":"{\"q\":42}"}
        });
        handle(&mut stream, done.clone()).unwrap();
        handle(
            &mut stream,
            json!({
                "type":"response.output_item.added",
                "output_index":1,
                "item":{"type":"function_call","call_id":"call-1","name":"lookup","arguments":""}
            }),
        )
        .unwrap();
        assert_eq!(choice(&stream, 0)["delta"]["role"], "assistant");
        assert_eq!(
            choice(&stream, 1)["delta"]["tool_calls"][0]["function"]["name"],
            "lookup"
        );
        assert_eq!(
            choice(&stream, 2)["delta"]["tool_calls"][0]["function"]["arguments"],
            "{\"q\":42}"
        );
        handle(&mut stream, done).unwrap();
        assert_eq!(stream.sink.chunks.len(), 3);
        let tool = stream.tools.get(&1).unwrap();
        assert_eq!(tool.index, 0);
        assert!(tool.saw_delta);
        assert_eq!(stream.tool_calls(), 1);
        assert_eq!(
            handle(
                &mut stream,
                json!({"type":"response.completed","response":{}})
            )
            .unwrap(),
            Some(Finish::ToolCalls)
        );
    }

    #[test]
    fn normal_text_and_reasoning_preserve_chunk_order() {
        let mut stream = stream();
        handle(
            &mut stream,
            json!({"type":"response.reasoning_summary_text.delta","delta":"think"}),
        )
        .unwrap();
        handle(
            &mut stream,
            json!({"type":"response.output_text.delta","delta":"hello"}),
        )
        .unwrap();
        handle(
            &mut stream,
            json!({"type":"response.refusal.delta","delta":" no"}),
        )
        .unwrap();
        assert_eq!(
            handle(
                &mut stream,
                json!({"type":"response.completed","response":{}})
            )
            .unwrap(),
            Some(Finish::Stop)
        );
        assert_eq!(choice(&stream, 0)["delta"]["role"], "assistant");
        assert_eq!(choice(&stream, 1)["delta"]["reasoning_content"], "think");
        assert_eq!(choice(&stream, 2)["delta"]["content"], "hello");
        assert_eq!(choice(&stream, 3)["delta"]["content"], " no");
        assert_eq!(choice(&stream, 4)["finish_reason"], "stop");
        assert_eq!(stream.sink.heads, 1);
        assert_eq!(stream.output_bytes, "thinkhello no".len());
        assert!(!stream.usage_seen);
    }

    #[test]
    fn terminal_emits_finish_and_usage() {
        let terminal = json!({
            "type":"response.completed",
            "response":{"usage":{"input_tokens":2,"output_tokens":1,"total_tokens":3}}
        });
        let mut stream = stream();
        assert_eq!(handle(&mut stream, terminal).unwrap(), Some(Finish::Stop));
        assert_eq!(choice(&stream, 1)["finish_reason"], "stop");
        assert_eq!(stream.sink.chunks[1]["usage"]["total_tokens"], 3);
        assert_eq!(stream.sink.chunks[1]["created"], 1);
        assert!(stream.usage_seen);
    }

    #[test]
    fn incomplete_maps_known_reasons_and_rejects_others() {
        let incomplete = |reason: &str| json!({"type":"response.incomplete","response":{"incomplete_details":{"reason":reason}}});
        assert_eq!(
            handle(&mut stream(), incomplete("max_output_tokens")).unwrap(),
            Some(Finish::Length)
        );
        assert_eq!(
            handle(&mut stream(), incomplete("content_filter")).unwrap(),
            Some(Finish::ContentFilter)
        );
        let error = handle(&mut stream(), incomplete("other")).unwrap_err();
        assert_eq!(error.code.as_deref(), Some(codes::INCOMPLETE));
    }

    #[test]
    fn upstream_failure_after_creation_does_not_start_the_stream() {
        let mut stream = stream();
        assert_eq!(
            handle(&mut stream, json!({"type":"response.created"})).unwrap(),
            None
        );
        let error = handle(
            &mut stream,
            json!({
                "type":"response.failed",
                "response":{"error":{"code":"rate_limit_exceeded","message":"Rate limit","retry_after":30}}
            }),
        )
        .unwrap_err();
        assert_eq!(error.status, Some(429));
        assert_eq!(error.code.as_deref(), Some("rate_limit_exceeded"));
        let delay = error
            .reset_at
            .unwrap()
            .saturating_sub(agent2api_wasm_sdk::now());
        assert!((25_000..=35_000).contains(&delay));
        assert!(!stream.started);
        assert_eq!(stream.sink.heads, 0);
    }

    #[test]
    fn output_limit_fails_without_finishing() {
        let limits = Limits {
            max_output_bytes: 4,
            ..Limits::DEFAULT
        };
        let mut stream = Translator::new("m", "id".into(), Recorder::default(), &limits);
        handle(
            &mut stream,
            json!({"type":"response.output_text.delta","delta":"abcd"}),
        )
        .unwrap();
        let error = handle(
            &mut stream,
            json!({"type":"response.output_text.delta","delta":"e"}),
        )
        .unwrap_err();
        assert_eq!(error.code.as_deref(), Some(codes::RESOURCE_LIMIT));
        assert!(stream
            .sink
            .chunks
            .iter()
            .all(|c| c["choices"][0]["finish_reason"].is_null()));
    }

    #[test]
    fn drive_returns_finish_and_propagates_transport_close() {
        let mut events = vec![
            json!({"type":"response.output_text.delta","delta":"hi"}),
            json!({"type":"response.completed","response":{}}),
        ]
        .into_iter();
        let mut translator = stream();
        let finish = drive(
            &mut translator,
            &Limits::DEFAULT,
            || 0,
            || Ok(events.next().expect("no read after terminal event")),
        )
        .unwrap();
        assert_eq!(finish, Finish::Stop);

        let mut translator = stream();
        let mut first = true;
        let error = drive(
            &mut translator,
            &Limits::DEFAULT,
            || 0,
            || {
                if std::mem::take(&mut first) {
                    Ok(json!({"type":"response.output_text.delta","delta":"hi"}))
                } else {
                    Err(Error::http(502, "closed").with_code(codes::WS_CLOSED))
                }
            },
        )
        .unwrap_err();
        assert_eq!(error.code.as_deref(), Some(codes::WS_CLOSED));
        assert!(translator.started);
        assert_eq!(translator.first_output_at, Some(0));
    }

    #[test]
    fn drive_enforces_stream_deadline() {
        let clock = std::cell::Cell::new(0);
        let limits = Limits {
            max_stream_ms: 100,
            ..Limits::DEFAULT
        };
        let mut stream = stream();
        let error = drive(
            &mut stream,
            &limits,
            || clock.get(),
            || {
                clock.set(clock.get() + 60);
                Ok(json!({"type":"response.in_progress"}))
            },
        )
        .unwrap_err();
        assert_eq!(error.status, Some(504));
        assert_eq!(error.code.as_deref(), Some(codes::STREAM_DEADLINE));
        assert_eq!(stream.events, 1);
    }
}
