//! ABI layer: provider metadata and the host method table only. Behaviour
//! lives in the modules below; dependencies run one way (see docs/architecture.md).

mod account;
mod activate;
mod auth;
mod chat;
mod client;
mod codes;
mod config;
mod diagnostics;
mod errors;
mod images;
mod models;
mod recovery;
mod request;
mod stream;
mod usage;

use agent2api_wasm_sdk::{self as sdk, json, Error, Result, Value};

const PROVIDER: &str = "halo-codex";

sdk::export_provider!(handle);

fn login_methods() -> Value {
    json!({"methods": [
      {"methodIndex": 0, "type": "oauth", "label": "Codex 设备授权", "browserMode":"external","prompts":[]},
      {
        "methodIndex": 1, "type": "api", "label": "导入 Codex 凭据",
        "prompts": [
          {"key": "accessToken", "label": "access token 或完整 auth.json", "type": "text", "secret": true},
          {"key": "refreshToken", "label": "refresh token（可选，可续期）", "type": "text", "secret": true, "optional": true}
        ]
    }]})
}

fn metadata() -> Value {
    let meta = json!({
        "id": PROVIDER, "label": "Halo Codex", "order": 46,
        "capabilities": {"chat": true, "stateful": true, "supports_default_model": false,
            "web_login":true,"refresh":true,"refresh_uses_account":true,"usage":true,
            "model_refresh":true,"images":true,"auto_activate":true,"checkin":true},
        "account_features": {
            "usage": true,
            "credit_detail": true,
            "credit_expiry": true,
            "identifier": ["accountId", "email", "loginName"],
            "expiry": ["expiresAt", "tokenExpiresAt"]
        },
        "checkin": { "daily": false, "modes": [], "growth": false,
            "description": "5 小时窗口自动激活：窗口可用时发一次最小请求开始计时，默认关闭。" },
        "default_models": models::fallback(),
        "settings_schema": config::schema(),
        "settings_group": { "label": "Halo Codex" }
    });
    sdk::error_rules::attach(meta, vec![], vec![])
}

fn status(params: &Value) -> u16 {
    params["status"]
        .as_u64()
        .and_then(|value| u16::try_from(value).ok())
        .unwrap_or(502)
}

fn admin(params: &Value) -> Result<Value> {
    let payload = &params["payload"];
    match params["action"].as_str().unwrap_or("") {
        "auth.methods" => Ok(login_methods()),
        "quota.sources" => Ok(usage::sources(payload.get("report").unwrap_or(payload))),
        "network.user-agent" => Ok(json!({ "accountWide": false })),
        "diagnostics.recent" => Ok(diagnostics::recent()),
        "errors.codes" => Ok(codes::table()),
        _ => Err(Error::unsupported()),
    }
}

fn handle(method: &str, mut params: Value) -> Result<Value> {
    match method {
        "init" => Ok(json!([metadata()])),
        "ping" => Ok(json!(true)),
        "provider.info" => Ok(metadata()),
        "account.normalize" => account::normalize(&params),
        "account.view" => Ok(account::public(&params["secret"])),
        "account.identity" => Ok(params["secret"]["identity"].clone()),
        "models.list" => models::list(&params),
        "models.refresh" => models::refresh(&params),
        "admin.action" => admin(&params),
        "usage.query" => usage::query(),
        "conversation" => {
            let account = auth::credentials(false)?;
            let body =
                sdk::take_body(&mut params).ok_or_else(|| Error::http(400, "请求缺少正文"))?;
            chat::forward(body, &params, &account)?;
            Ok(Value::Null)
        }
        "token.ensure" => Ok(auth::credentials(false)?["accessToken"].clone()),
        "token.refresh" => Ok(auth::credentials(true)?["accessToken"].clone()),
        "token.expiring" => Ok(json!(auth::expiring(&params)?)),
        "login.start" => auth::start(&params),
        "login.poll" => auth::poll(),
        "login.cancel" => auth::cancel(),
        "reasoning_patch" => Ok(models::reasoning_patch(&params)),
        "is_error_response" => Ok(json!(errors::is_error_response(&params))),
        "refusal_markers" => Ok(json!({ "finishes": ["content_filter"], "markers": [] })),
        "cooldown_models" => Ok(models::cooldown_models(&params)),
        "classify" => Ok(errors::classify(status(&params), &params["body"])),
        "error.policy" => Ok(errors::policy(status(&params), &params["body"])),
        "retry.decision" => Ok(errors::retry(&params)),
        "retry_advice" => Ok(errors::advice(&params)),
        "images.capabilities" => Ok(json!({ "generation": true, "editing": true })),
        "images.generate" => images::generate(&params, false),
        "images.edit" => images::generate(&params, true),
        "tasks.list" => Ok(activate::tasks_list()),
        "tasks.categories" => Ok(activate::tasks_categories()),
        "tasks.run" => activate::run(&params),
        _ => Err(Error::unsupported()),
    }
}
