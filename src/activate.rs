//! 5 小时用量窗口自动激活（宿主 `tasks.v1` 定时任务）。
//!
//! 目标：5 小时额度窗口一旦可用，就发一次最小请求把新窗口“激活”并开始计时，
//! 随后记录窗口到期时间（`activeUntil`）；到期后再判断一次。
//!
//! 约束：
//! - 台账放在 `Scope::Account`，按 `activeUntil` 去重，同一窗口最多激活一次；
//! - 默认关闭（`tasks.list` 里 `enabled: false`），由宿主界面开关；
//! - 不写客户端流：激活请求直连 `/codex/responses` 并读完即丢；
//! - 任何失败都返回 `success: true` 的“未确认/稍后重试”，不把定时任务判红。

use super::{
    auth,
    client::{self, Login, Surface},
    config, models, usage,
};
use agent2api_wasm_sdk::{
    self as sdk, http, json,
    state::{self, Scope},
    Error, Result, Value,
};

pub const TASK_ID: &str = "codex-5h-activate";
const LEDGER_KEY: &str = "codex5h-activation";
const LEDGER_SCHEMA: u32 = 1;
/// 5 小时窗口长度；上游缺少 `reset_at` 时兜底。
const WINDOW_MS: i64 = 18_000_000;
/// 激活失败后的重试间隔。
const RETRY_MS: i64 = 5 * 60_000;

/// 宿主 `tasks.list`：申报定时任务，默认关闭。
pub fn tasks_list() -> Value {
    json!([{
        "id": TASK_ID,
        "label": "5 小时窗口自动激活",
        "enabled": false,
        "times": [],
        "interval_ms": config::auto_activate_interval_minutes() * 60_000,
        "utc_offset_minutes": 480,
        "checkin": false
    }])
}

/// 宿主 `tasks.categories`：维护类任务，不授予签到/领取权限。
pub fn tasks_categories() -> Value {
    json!({ TASK_ID: "maintenance" })
}

/// 读取激活台账（不存在时为空值）。
pub fn read_ledger() -> Result<Value> {
    Ok(state::get(Scope::Account, LEDGER_KEY, LEDGER_SCHEMA)?.value)
}

fn record(snapshot: &state::Snapshot, value: Value) -> Result<bool> {
    state::compare_exchange(
        Scope::Account,
        LEDGER_KEY,
        LEDGER_SCHEMA,
        snapshot.revision,
        value,
        0,
    )
}

/// 宿主 `tasks.run`：状态驱动——未激活就激活并记录到期时间，到期后再判断。
pub fn run(params: &Value) -> Result<Value> {
    if params["task"].as_str() != Some(TASK_ID) {
        return Err(Error::unsupported());
    }
    let now = sdk::now();
    let snapshot = state::get(Scope::Account, LEDGER_KEY, LEDGER_SCHEMA)?;
    let active_until = snapshot.value["activeUntil"].as_i64().unwrap_or(0);
    if active_until > now {
        return Ok(sdk::tasks::result(
            true,
            &format!("5 小时窗口激活中，到期 {}", human(active_until)),
        ));
    }

    let mut credentials = auth::credentials(false)?;
    let report = match usage::read_raw(&mut credentials) {
        Ok(report) => report,
        Err(error) => {
            return Ok(sdk::tasks::result(
                true,
                &format!("读取 Codex 用量失败：{}；下轮重试", error.message),
            ));
        }
    };
    let current = sdk::account()?;
    if current["secret"]["accessToken"] != credentials["accessToken"]
        || current["secret"]["identity"] != credentials["identity"]
    {
        return Err(Error::http(409, "查询 Codex 额度时账号凭据已更新，请重试"));
    }
    let Some(window) = usage::five_hour(&report) else {
        return Ok(sdk::tasks::result(true, "该账号没有 5 小时窗口，已跳过"));
    };
    if window.exhausted() {
        let until = window
            .resets_at
            .filter(|at| *at > now)
            .unwrap_or(now + WINDOW_MS);
        let _ = record(
            &snapshot,
            json!({ "state": "waiting", "activeUntil": until, "windowResetsAt": until, "checkedAt": now }),
        );
        return Ok(sdk::tasks::result(
            true,
            &format!("5 小时额度已用尽，等待重置：{}", human(until)),
        ));
    }

    let mut token = credentials["accessToken"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    let account = credentials["accountId"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    if token.is_empty() || account.is_empty() {
        return Err(client::login_required());
    }
    let model = config::auto_activate_model().unwrap_or_else(models::default_chat_model);
    let max_tokens = config::auto_activate_max_tokens();
    let mut attempt = activation_request(&token, &account, &model, max_tokens);
    if matches!(attempt, Err(ref error) if error.status == Some(401)) {
        credentials = auth::after_rejection(&credentials)?;
        token = credentials["accessToken"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        attempt = activation_request(&token, &account, &model, max_tokens);
    }
    let (status, confirmed) = match attempt {
        Ok(result) => result,
        Err(error) => {
            let _ = retry_later(&snapshot, now);
            return Ok(sdk::tasks::result(
                true,
                &format!(
                    "激活请求失败：{}；{} 后重试",
                    error.message,
                    human(now + RETRY_MS)
                ),
            ));
        }
    };
    if !(200..300).contains(&status) || !confirmed {
        let _ = retry_later(&snapshot, now);
        return Ok(sdk::tasks::result(
            true,
            &format!(
                "激活请求未成功（HTTP {status}）；{} 后重试",
                human(now + RETRY_MS)
            ),
        ));
    }

    let until = now + WINDOW_MS;
    let saved = record(
        &snapshot,
        json!({
            "state": "activated",
            "activeUntil": until,
            "activatedAt": now,
            "activatedWindowResetsAt": window.resets_at,
            "model": model.clone(),
            "usedPercentBefore": window.used_percent
        }),
    )
    .unwrap_or(false);
    let mut message = format!("已激活下一个 5 小时窗口，到期 {}", human(until));
    if !saved {
        message.push_str("；台账已被并发更新，以最新状态为准");
    }
    Ok(sdk::tasks::result(true, &message))
}

fn retry_later(snapshot: &state::Snapshot, now: i64) -> Result<bool> {
    record(
        snapshot,
        json!({ "state": "retry", "activeUntil": now + RETRY_MS, "checkedAt": now }),
    )
}

/// 最小激活请求：直连 `/codex/responses`，读到结束或 `[DONE]` 即丢弃正文。
/// 返回 `(HTTP 状态, 是否确认窗口已开始)`。
fn activation_request(
    token: &str,
    account: &str,
    model: &str,
    max_tokens: i64,
) -> Result<(u16, bool)> {
    let login = Login { token, account };
    let mut headers = client::headers(login, Surface::Chat)?;
    headers["Accept"] = json!("text/event-stream");
    let mut body = json!({
        "model": model,
        "instructions": "",
        "input": [{"type":"message","role":"user","content":[{"type":"input_text","text":"ok"}]}],
        "stream": true,
        "store": false,
        "parallel_tool_calls": false
    });
    if max_tokens > 0 {
        body["max_output_tokens"] = json!(max_tokens);
    }
    let mut response = http::open("POST", client::RESPONSES_URL, headers, Some(&body))?;
    let status = response.status;
    if !(200..300).contains(&status) {
        return Ok((status, false));
    }
    let mut buffer = Vec::new();
    while let Some(chunk) = response.read()? {
        if buffer.len().saturating_add(chunk.len()) > 256 * 1024 {
            break;
        }
        buffer.extend_from_slice(&chunk);
        if buffer.windows(6).any(|window| window == b"[DONE]") {
            break;
        }
    }
    let text = String::from_utf8_lossy(&buffer);
    let failed = text.contains("\"type\":\"error\"")
        || text.contains("\"type\": \"error\"")
        || text.contains("response.failed");
    Ok((status, !failed))
}

/// 把毫秒时间戳写成 `YYYY-MM-DD HH:MM UTC`，仅供任务消息展示。
fn human(at: i64) -> String {
    if at <= 0 {
        return "未知".into();
    }
    let seconds = at.div_euclid(1000);
    let days = seconds.div_euclid(86_400);
    let rest = seconds.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    format!(
        "{year:04}-{month:02}-{day:02} {:02}:{:02} UTC",
        rest / 3600,
        (rest % 3600) / 60
    )
}

/// Howard Hinnant 的 civil-from-days，避免为一个展示字符串引入格式化特性。
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if month <= 2 { year + 1 } else { year }, month, day)
}
