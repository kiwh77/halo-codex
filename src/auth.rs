use super::{account, client};
use agent2api_wasm_sdk::{
    self as sdk, http, json, login,
    state::{self, Scope},
    AccountLock, Error, Result, Value,
};

const CLIENT: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
const TOKEN: &str = "https://auth.openai.com/oauth/token";
const KEY: &str = "codex-device";
const TTL: i64 = 900_000;
const LEAD: i64 = 300_000;

fn put(snapshot: &state::Snapshot, value: Value, ttl: i64) -> Result<()> {
    if state::compare_exchange(Scope::Login, KEY, 1, snapshot.revision, value, ttl)? {
        Ok(())
    } else {
        Err(Error::http(409, "Codex 授权状态已变化，请重新发起"))
    }
}

fn auth_error_detail(body: &Value) -> Option<String> {
    body.get("error")
        .and_then(|error| {
            error
                .as_str()
                .or_else(|| error.get("message").and_then(Value::as_str))
                .or_else(|| error.get("code").and_then(Value::as_str))
        })
        .or_else(|| body.get("error_description").and_then(Value::as_str))
        .or_else(|| body.get("message").and_then(Value::as_str))
        .map(str::trim)
        .filter(|value| !value.is_empty() && value.len() <= 160)
        .map(str::to_owned)
}

fn auth_http_error(status: u16, fallback: &str, body: &Value) -> Error {
    match auth_error_detail(body) {
        Some(detail) => Error::http(status, format!("{fallback}：{detail}")),
        None => Error::http(status, fallback),
    }
}

fn post_json(url: &str, value: Value) -> Result<(u16, Value)> {
    let response = http::open(
        "POST",
        url,
        json!({"Content-Type":"application/json","Accept":"application/json"}),
        Some(&value),
    )?;
    let status = response.status;
    // Response::json discards OAuth error bodies on non-2xx responses.
    let body = response
        .bytes(4 * 1024 * 1024)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or(Value::Null);
    Ok((status, body))
}

pub fn start(params: &Value) -> Result<Value> {
    let flow = params["flow"]
        .as_str()
        .ok_or_else(|| Error::http(400, "缺少授权流程标识"))?;
    let before = state::get(Scope::Login, KEY, 1)?;
    if !before.value.is_null() {
        return Err(Error::http(409, "Codex 授权流程已存在"));
    }
    let (status, reply) = post_json(
        "https://auth.openai.com/api/accounts/deviceauth/usercode",
        json!({"client_id":CLIENT}),
    )?;
    if !(200..300).contains(&status) {
        return Err(auth_http_error(status, "获取 Codex 设备验证码失败", &reply));
    }
    let device = reply["device_auth_id"]
        .as_str()
        .filter(|v| !v.is_empty())
        .ok_or_else(|| Error::http(502, "授权响应缺少设备标识"))?;
    let code = reply
        .get("user_code")
        .or_else(|| reply.get("usercode"))
        .and_then(Value::as_str)
        .filter(|v| !v.is_empty() && v.len() <= 64 && !v.chars().any(char::is_control))
        .ok_or_else(|| Error::http(502, "授权响应缺少验证码"))?;
    let interval = reply["interval"]
        .as_i64()
        .or_else(|| reply["interval"].as_str()?.parse().ok())
        .unwrap_or(5)
        .clamp(1, 60)
        * 1000;
    let now = sdk::now();
    put(
        &before,
        json!({"device":device,"code":code,"interval":interval,"nextAt":now+interval,"expiresAt":now+TTL,"busy":false}),
        TTL,
    )?;
    Ok(
        json!({"flow":flow,"url":"https://auth.openai.com/codex/device","poll_interval_ms":interval,
        "instructions":format!("打开 OpenAI 官方页面并输入验证码：{code}"),
        "external_browser":true,"allowed_hosts":["auth.openai.com","chatgpt.com"],
        "login_ui":{"browserMode":"external","manualCallback":false,"callbackInput":"url","captureCallback":false}}),
    )
}

pub fn poll() -> Result<Value> {
    let before = state::get(Scope::Login, KEY, 1)?;
    let now = sdk::now();
    let deadline = before.value["expiresAt"].as_i64().unwrap_or(0);
    if before.value.is_null() || deadline <= now {
        return Ok(json!({"state":"failed","message":"Codex 设备验证码已过期"}));
    }
    if before.value["busy"] == true || before.value["nextAt"].as_i64().unwrap_or(0) > now {
        return Ok(login::pending(None));
    }
    let mut flow = before.value.clone();
    flow["busy"] = json!(true);
    put(&before, flow.clone(), deadline - now)?;
    let reserved = state::get(Scope::Login, KEY, 1)?;
    if reserved.value != flow {
        return Err(Error::http(409, "Codex 授权已取消"));
    }
    let exchange = post_json(
        "https://auth.openai.com/api/accounts/deviceauth/token",
        json!({"device_auth_id":flow["device"],"user_code":flow["code"]}),
    );
    let (status, reply) = match exchange {
        Ok(result) => result,
        Err(_) => (0, Value::Null),
    };
    if matches!(status, 0 | 403 | 404) {
        flow["busy"] = json!(false);
        flow["nextAt"] = json!(sdk::now() + flow["interval"].as_i64().unwrap_or(5000));
        put(&reserved, flow, (deadline - sdk::now()).max(1000))?;
        return Ok(login::pending(None));
    }
    put(&reserved, Value::Null, 1000)?;
    if !(200..300).contains(&status) {
        return Err(auth_http_error(status, "查询 Codex 授权失败", &reply));
    }
    let code = reply["authorization_code"]
        .as_str()
        .ok_or_else(|| Error::http(502, "Codex 授权响应缺少授权码"))?;
    let verifier = reply["code_verifier"]
        .as_str()
        .ok_or_else(|| Error::http(502, "Codex 授权响应缺少校验值"))?;
    let form = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("grant_type", "authorization_code")
        .append_pair("client_id", CLIENT)
        .append_pair("code", code)
        .append_pair("code_verifier", verifier)
        .append_pair(
            "redirect_uri",
            "https://auth.openai.com/deviceauth/callback",
        )
        .finish();
    let response = http::open_raw(
        "POST",
        TOKEN,
        json!({"Content-Type":"application/x-www-form-urlencoded"}),
        Some(form.as_bytes()),
    )?;
    let status = response.status;
    let body = response.json().unwrap_or(Value::Null);
    if !(200..300).contains(&status) {
        return Err(auth_http_error(status, "换取 Codex 登录凭据失败", &body));
    }
    Ok(login::done(account::normalized(from_tokens(&body, None)?)))
}

pub fn cancel() -> Result<Value> {
    let snapshot = state::get(Scope::Login, KEY, 1)?;
    put(&snapshot, Value::Null, 1000)?;
    Ok(Value::Null)
}

fn from_tokens(tokens: &Value, old: Option<&Value>) -> Result<Value> {
    let access = tokens["access_token"]
        .as_str()
        .ok_or_else(|| Error::http(502, "Codex 未返回访问凭据"))?;
    let mut secret = account::normalize_access(access)?;
    let refresh = tokens["refresh_token"]
        .as_str()
        .filter(|v| !v.is_empty())
        .or_else(|| old?.get("refreshToken")?.as_str().filter(|v| !v.is_empty()))
        .ok_or_else(|| Error::http(502, "Codex 未返回续期凭据"))?;
    secret["refreshToken"] = json!(refresh);
    Ok(secret)
}

fn due(secret: &Value, lead: i64) -> bool {
    secret["expiresAt"].as_i64().unwrap_or(0) <= sdk::now().saturating_add(lead)
}

fn can_use_current(force: bool, secret: &Value, status: Option<u16>, now: i64) -> bool {
    !force
        && matches!(status, None | Some(408 | 425 | 429 | 500..=599))
        && secret["accessToken"]
            .as_str()
            .is_some_and(|token| !token.is_empty())
        && secret["expiresAt"]
            .as_i64()
            .is_some_and(|expires| expires > now)
}

pub fn expiring(params: &Value) -> Result<bool> {
    let account = sdk::account()?;
    let secret = &account["secret"];
    Ok(refresh_token(secret).is_some() && due(secret, sdk::expiring_lead(params, LEAD)))
}

fn refresh_token(secret: &Value) -> Option<&str> {
    secret["refreshToken"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn checked(secret: Value) -> Result<Value> {
    client::login(&secret)?;
    Ok(secret)
}

pub fn credentials(force: bool) -> Result<Value> {
    load(force, None)
}

// Compare against the token actually rejected, even if another request
// refreshed the account before we acquired its lock.
pub fn after_rejection(rejected: &Value) -> Result<Value> {
    let next = load(true, Some(rejected))?;
    if next["accessToken"] == rejected["accessToken"] {
        return Err(client::login_required());
    }
    Ok(next)
}

fn load(force: bool, rejected: Option<&Value>) -> Result<Value> {
    let mut initial = sdk::account()?;
    let secret = initial
        .as_object_mut()
        .and_then(|record| record.remove("secret"))
        .ok_or_else(client::login_required)?;
    if !force && (!due(&secret, LEAD) || refresh_token(&secret).is_none()) {
        return checked(secret);
    }
    let _lock = AccountLock::acquire()?;
    let account = sdk::account()?;
    let current = &account["secret"];
    let expected = rejected.unwrap_or(&secret);
    if current["identity"] != expected["identity"] || current["accountId"] != expected["accountId"]
    {
        return Err(Error::http(409, "Codex 账号身份已变化"));
    }
    if current["accessToken"] != expected["accessToken"] || !force && !due(current, LEAD) {
        return checked(current.clone());
    }
    let token = refresh_token(current).ok_or_else(client::login_required)?;
    let refresh = post_json(
        TOKEN,
        json!({"grant_type":"refresh_token","client_id":CLIENT,"refresh_token":token}),
    )
    .and_then(|(status, tokens)| {
        if (200..300).contains(&status) {
            Ok(tokens)
        } else {
            let code = tokens["error"]["code"]
                .as_str()
                .or_else(|| tokens["error"].as_str());
            if status == 401
                || (matches!(status, 400 | 403)
                    && matches!(
                        code,
                        Some(
                            "invalid_grant"
                                | "invalid_refresh_token"
                                | "refresh_token_expired"
                                | "refresh_token_revoked"
                                | "refresh_token_reused"
                        )
                    ))
            {
                Err(client::login_required())
            } else {
                Err(auth_http_error(status, "Codex 登录续期失败", &tokens))
            }
        }
    });
    let tokens = match refresh {
        Ok(tokens) => tokens,
        Err(error) if can_use_current(force, current, error.status, sdk::now()) => {
            return checked(current.clone());
        }
        Err(error) => return Err(error),
    };
    let new = from_tokens(&tokens, Some(current))?;
    if new["identity"] != current["identity"] {
        return Err(Error::http(409, "Codex 账号身份已变化"));
    }
    let saved = sdk::host(
        "account.update",
        json!({"expect":current,"secret":new,"public":account::public(&new)}),
    )?;
    if saved["updated"] != true {
        return Err(Error::http(409, "保存 Codex 续期凭据失败"));
    }
    Ok(new)
}

/// Only replay a read after an explicit upstream 401. Keep the successful
/// credential for the caller's post-read account consistency check.
pub fn read_json(
    secret: &mut Value,
    url: &str,
    headers: impl Fn(client::Login<'_>) -> Result<Value>,
) -> Result<Value> {
    for attempt in 0..=1 {
        let response = http::open("GET", url, headers(client::login(secret)?)?, None)?;
        if response.status != 401 {
            return response.json();
        }
        drop(response);
        if attempt == 0 {
            *secret = after_rejection(secret)?;
        }
    }
    Err(client::login_required())
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};

    #[test]
    fn refresh_response_with_empty_refresh_token_keeps_the_old_one() {
        let payload = URL_SAFE_NO_PAD.encode(
            json!({
                "exp": sdk::now() / 1000 + 3600,
                "https://api.openai.com/auth": {"chatgpt_account_id": "acct-1"}
            })
            .to_string(),
        );
        let access = format!("hdr.{payload}.sig");
        let old = json!({"refreshToken": "old-refresh-token-value-1234567890"});
        let new = from_tokens(
            &json!({"access_token": access, "refresh_token": ""}),
            Some(&old),
        )
        .unwrap();
        assert_eq!(new["refreshToken"], old["refreshToken"]);
    }

    #[test]
    fn only_automatic_transient_failures_can_use_an_unexpired_token() {
        let secret = json!({"accessToken":"current-token","expiresAt":1000});
        assert!(can_use_current(false, &secret, None, 999));
        assert!(can_use_current(false, &secret, Some(503), 999));
        assert!(!can_use_current(true, &secret, Some(503), 999));
        assert!(!can_use_current(false, &secret, Some(503), 1000));
        assert!(!can_use_current(false, &secret, Some(401), 999));
    }
}
