use agent2api_wasm_sdk::{self as sdk, json, Result, Value};

pub const TRANSPORT_WS: &str = "websocket";
pub const TRANSPORT_HTTP: &str = "http-sse";
/// Mainstream Codex CLI semver (`originator/version` and `?client_version=`). Prefer a
/// version that matches `~/.codex/models_cache.json` / current `@openai/codex`. Bumped at
/// release time to track the current mainstream CLI; users can still override in settings.
pub const DEFAULT_CLIENT_VERSION: &str = "0.177.4";
/// Catalog / usage identity; chat WebSocket historically used `pi` and stays that way unless overridden.
pub const DEFAULT_ORIGINATOR: &str = "codex_cli_rs";
pub const DEFAULT_CHAT_ORIGINATOR: &str = "pi";
pub const REASONING_AUTO: &str = "auto";

pub fn schema() -> Value {
    json!({
        "version": 1,
        "title": "Halo Codex 设置",
        "description": "控制对话转发、客户端身份与默认推理强度；模型列表在登录后从 Codex 目录读取。",
        "runtime_overrides": false,
        "fields": [
            {
                "key": "transport",
                "label": "转发方式",
                "type": "select",
                "default": TRANSPORT_WS,
                "description": "WebSocket 为默认长连接；HTTP SSE 走 POST /codex/responses 流式接口。",
                "options": [
                    { "value": TRANSPORT_WS, "label": "WebSocket" },
                    { "value": TRANSPORT_HTTP, "label": "HTTP SSE" }
                ]
            },
            {
                "key": "maxStreamContinues",
                "type": "number",
                "label": "断流续写上限",
                "minimum": 0, "maximum": MAX_CONTINUES, "default": MAX_CONTINUES,
                "description": "纯文本断流后重新请求的次数，默认 5，设为 0 关闭。可能增加用量、延迟或重复输出。"
            },
            {
                "key": "clientVersion",
                "label": "Codex 客户端版本",
                "type": "string",
                "default": DEFAULT_CLIENT_VERSION,
                "trim": true,
                "empty_is_default": true,
                "max_length": 32,
                "pattern": "^[0-9]+(\\.[0-9]+){1,3}([.-][0-9A-Za-z]+)*$",
                "description": "上报给 Codex 的 client_version / User-Agent 版本段，建议与本机 Codex CLI（models_cache）一致；发版时会跟到主流版本，仍可在此覆盖。"
            },
            {
                "key": "originator",
                "label": "Originator",
                "type": "string",
                "default": DEFAULT_ORIGINATOR,
                "trim": true,
                "empty_is_default": true,
                "max_length": 64,
                "description": "上游 originator。目录/用量默认 codex_cli_rs；对话默认仍用 pi（可在此覆盖）。"
            },
            {
                "key": "reasoningEffort",
                "label": "默认推理强度",
                "type": "select",
                "default": REASONING_AUTO,
                "description": "请求未带 reasoning / reasoning_effort 时使用；auto 表示不强制覆盖。",
                "options": [
                    { "value": REASONING_AUTO, "label": "跟随请求（auto）" },
                    { "value": "minimal", "label": "minimal" },
                    { "value": "low", "label": "low" },
                    { "value": "medium", "label": "medium" },
                    { "value": "high", "label": "high" },
                    { "value": "xhigh", "label": "xhigh" },
                    { "value": "max", "label": "max" }
                ]
            },
            {
                "key": "autoActivateModel",
                "label": "5 小时激活所用模型",
                "type": "string",
                "default": "",
                "trim": true,
                "max_length": 64,
                "description": "定时任务发最小请求以激活下一个 5 小时窗口时使用的对话模型；留空则用内置默认模型。每激活一个 5 小时窗口消耗一次极小的请求额度。"
            },
            {
                "key": "autoActivateMaxOutput",
                "type": "number",
                "label": "激活请求输出上限",
                "minimum": 1, "maximum": 256, "default": DEFAULT_ACTIVATE_TOKENS,
                "description": "激活请求的输出上限，越小越省额度，默认 16。"
            },
            {
                "key": "autoActivateIntervalMinutes",
                "type": "number",
                "label": "检查间隔（分钟）",
                "minimum": 5, "maximum": 120, "default": 10,
                "description": "定时任务轮询间隔。任务只在当前 5 小时窗口到期后才重新判断，间隔本身不额外消耗额度。"
            }
        ]
    })
}

const MAX_CONTINUES: u8 = 5;
const DEFAULT_ACTIVATE_TOKENS: i64 = 16;
const DEFAULT_ACTIVATE_INTERVAL_MINUTES: i64 = 10;

pub fn max_stream_continues() -> u8 {
    let Ok(value) = sdk::settings::get("maxStreamContinues") else {
        return 0;
    };
    if value.is_null() {
        return MAX_CONTINUES;
    }
    value
        .as_f64()
        .or_else(|| value.as_str()?.trim().parse().ok())
        .filter(|n| n.fract() == 0.0 && (0.0..=f64::from(MAX_CONTINUES)).contains(n))
        .unwrap_or(0.0) as u8
}

/// Model used for the 5-hour activation request; empty falls back to the
/// built-in default model.
pub fn auto_activate_model() -> Option<String> {
    let value = sdk::settings::get("autoActivateModel").unwrap_or(Value::Null);
    let trimmed = value.as_str().map(str::trim).unwrap_or("");
    if trimmed.is_empty()
        || trimmed.len() > 64
        || !trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
    {
        None
    } else {
        Some(trimmed.to_string())
    }
}

pub fn auto_activate_max_tokens() -> i64 {
    let value = sdk::settings::get("autoActivateMaxOutput").unwrap_or(Value::Null);
    let value = value
        .as_i64()
        .or_else(|| value.as_str()?.trim().parse().ok())
        .unwrap_or(DEFAULT_ACTIVATE_TOKENS);
    value.clamp(1, 256)
}

pub fn auto_activate_interval_minutes() -> i64 {
    let value = sdk::settings::get("autoActivateIntervalMinutes").unwrap_or(Value::Null);
    let value = value
        .as_i64()
        .or_else(|| value.as_str()?.trim().parse().ok())
        .unwrap_or(DEFAULT_ACTIVATE_INTERVAL_MINUTES);
    value.clamp(5, 120)
}

pub fn transport() -> Result<String> {
    let value = sdk::settings::get("transport")?;
    Ok(match value.as_str().map(str::trim).unwrap_or("") {
        TRANSPORT_HTTP => TRANSPORT_HTTP.into(),
        _ => TRANSPORT_WS.into(),
    })
}

pub fn client_version() -> Result<String> {
    Ok(sanitize_version(
        sdk::settings::get("clientVersion")?
            .as_str()
            .map(str::trim)
            .unwrap_or(""),
    ))
}

pub fn originator(for_chat: bool) -> Result<String> {
    let value = sdk::settings::get("originator")?;
    let trimmed = value.as_str().map(str::trim).unwrap_or("");
    if trimmed.is_empty() {
        return Ok(if for_chat {
            DEFAULT_CHAT_ORIGINATOR.into()
        } else {
            DEFAULT_ORIGINATOR.into()
        });
    }
    Ok(sanitize_token(
        trimmed,
        if for_chat {
            DEFAULT_CHAT_ORIGINATOR
        } else {
            DEFAULT_ORIGINATOR
        },
    ))
}

pub fn user_agent(for_chat: bool) -> Result<String> {
    let originator = originator(for_chat)?;
    let version = client_version()?;
    Ok(format!(
        "{originator}/{version} Halo-Codex/{}",
        env!("CARGO_PKG_VERSION")
    ))
}

pub fn reasoning_effort() -> Result<Option<String>> {
    let value = sdk::settings::get("reasoningEffort")?;
    Ok(match value.as_str().map(str::trim).unwrap_or("") {
        "" | REASONING_AUTO => None,
        effort
            if matches!(
                effort,
                "minimal" | "low" | "medium" | "high" | "xhigh" | "max"
            ) =>
        {
            Some(effort.into())
        }
        _ => None,
    })
}

fn sanitize_version(trimmed: &str) -> String {
    if trimmed.is_empty()
        || trimmed.len() > 32
        || !trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
        || !trimmed.as_bytes()[0].is_ascii_digit()
    {
        DEFAULT_CLIENT_VERSION.into()
    } else {
        trimmed.to_string()
    }
}

fn sanitize_token(trimmed: &str, fallback: &str) -> String {
    if trimmed.is_empty()
        || trimmed.len() > 64
        || !trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
    {
        fallback.into()
    } else {
        trimmed.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitizes_version_and_originator_boundaries() {
        assert_eq!(sanitize_version("1.2.3-beta_1"), "1.2.3-beta_1");
        assert_eq!(sanitize_version(&"1".repeat(32)), "1".repeat(32));
        for invalid in ["", "version", "1.2\r\nX-Test: injected", "版本", "1/2"] {
            assert_eq!(sanitize_version(invalid), DEFAULT_CLIENT_VERSION);
        }
        assert_eq!(sanitize_version(&"1".repeat(33)), DEFAULT_CLIENT_VERSION);

        assert_eq!(
            sanitize_token("codex_cli-rs.1_test", "fallback"),
            "codex_cli-rs.1_test"
        );
        assert_eq!(sanitize_token(&"a".repeat(64), "fallback"), "a".repeat(64));
        for invalid in ["", "bad token", "bad\r\nheader", "客户端"] {
            assert_eq!(sanitize_token(invalid, "fallback"), "fallback");
        }
        assert_eq!(sanitize_token(&"a".repeat(65), "fallback"), "fallback");
    }
}
