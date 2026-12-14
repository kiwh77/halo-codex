//! Upstream client primitives shared by chat, images, models and usage:
//! endpoint URLs, credential gating, identity headers and request ids.
//! Keeping them in one place guarantees every surface sends the same identity.

use super::{codes, config};
use agent2api_wasm_sdk::{self as sdk, json, Error, Result, Value};

pub const RESPONSES_URL: &str = "https://chatgpt.com/backend-api/codex/responses";
pub const RESPONSES_WS_URL: &str = "wss://chatgpt.com/backend-api/codex/responses";
pub const MODELS_URL: &str = "https://chatgpt.com/backend-api/codex/models";
pub const USAGE_URL: &str = "https://chatgpt.com/backend-api/wham/usage";
pub const SUBSCRIPTIONS_URL: &str = "https://chatgpt.com/backend-api/subscriptions";
pub const IMAGE_EDITS_URL: &str = "https://chatgpt.com/backend-api/codex/images/edits";
pub const IMAGE_GENERATIONS_URL: &str = "https://chatgpt.com/backend-api/codex/images/generations";

/// Which client identity to present. Chat uses the configurable chat
/// originator; every other backend call uses the Codex CLI identity.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Surface {
    Chat,
    Backend,
}

impl Surface {
    fn for_chat(self) -> bool {
        self == Self::Chat
    }
}

/// Access token and account id of a usable (non-expired) login.
#[derive(Clone, Copy, Debug)]
pub struct Login<'a> {
    pub token: &'a str,
    pub account: &'a str,
}

pub fn login_required() -> Error {
    Error::http(401, "Codex 登录已失效，请重新授权").with_code(codes::LOGIN_REQUIRED)
}

/// Validates a stored secret at `now`; expired or partial logins are 401 `codex_login_required`.
pub fn login_at(secret: &Value, now: i64) -> Result<Login<'_>> {
    let token = secret["accessToken"].as_str().unwrap_or_default();
    let account = secret["accountId"].as_str().unwrap_or_default();
    if token.trim().is_empty()
        || account.trim().is_empty()
        || secret["expiresAt"].as_i64().unwrap_or(0) <= now
    {
        return Err(login_required());
    }
    Ok(Login { token, account })
}

pub fn login(secret: &Value) -> Result<Login<'_>> {
    login_at(secret, sdk::now())
}

/// Identity headers from explicit values (pure, unit-tested).
pub fn identity(login: Login<'_>, originator: &str, user_agent: &str, version: &str) -> Value {
    json!({
        "Authorization": format!("Bearer {}", login.token),
        "ChatGPT-Account-Id": login.account,
        "chatgpt-account-id": login.account,
        "originator": originator,
        "User-Agent": user_agent,
        "version": version,
    })
}

/// Identity headers from settings; fails when settings are unreadable.
pub fn headers(login: Login<'_>, surface: Surface) -> Result<Value> {
    Ok(identity(
        login,
        &config::originator(surface.for_chat())?,
        &config::user_agent(surface.for_chat())?,
        &config::client_version()?,
    ))
}

/// Identity headers that fall back to built-in defaults when settings are
/// unreadable. Used by best-effort reporting (quota) that must not fail on config.
pub fn headers_lenient(login: Login<'_>, surface: Surface) -> Value {
    headers(login, surface).unwrap_or_else(|_| {
        identity(
            login,
            config::DEFAULT_ORIGINATOR,
            &format!(
                "{}/{}",
                config::DEFAULT_ORIGINATOR,
                config::DEFAULT_CLIENT_VERSION
            ),
            config::DEFAULT_CLIENT_VERSION,
        )
    })
}

/// URL-safe base64 of `len` host random bytes.
pub fn random_id(len: usize) -> Result<String> {
    Ok(sdk::host("random.bytes", json!({ "length": len }))?
        .as_str()
        .unwrap_or_default()
        .replace('+', "-")
        .replace('/', "_"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn login_requires_token_account_and_future_expiry() {
        let ok = json!({"accessToken":"t","accountId":"a","expiresAt":10});
        let login = login_at(&ok, 5).unwrap();
        assert_eq!((login.token, login.account), ("t", "a"));
        for secret in [
            json!({"accessToken":"t","accountId":"a","expiresAt":5}),
            json!({"accessToken":"","accountId":"a","expiresAt":10}),
            json!({"accessToken":"t","expiresAt":10}),
            Value::Null,
        ] {
            let error = login_at(&secret, 5).unwrap_err();
            assert_eq!(error.status, Some(401));
            assert_eq!(error.code.as_deref(), Some(codes::LOGIN_REQUIRED));
        }
    }

    #[test]
    fn identity_carries_bearer_account_and_client() {
        let login = Login {
            token: "t",
            account: "a",
        };
        let headers = identity(login, "pi", "pi/1 Halo-Codex/x", "1");
        assert_eq!(headers["Authorization"], "Bearer t");
        assert_eq!(headers["ChatGPT-Account-Id"], "a");
        assert_eq!(headers["chatgpt-account-id"], "a");
        assert_eq!(headers["originator"], "pi");
        assert_eq!(headers["version"], "1");
    }
}
