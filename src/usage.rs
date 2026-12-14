//! Codex subscription allowance and purchased credit reporting.
//! Report normalization adapted from Agent2API v3.5.1, AGPL-3.0-only.

use super::{
    auth,
    client::{self, Login, Surface},
    PROVIDER,
};
use agent2api_wasm_sdk::{self as sdk, http, json, Error, Result, Value};

fn headers(token: &str, account: &str) -> Value {
    let mut headers = client::headers_lenient(Login { token, account }, Surface::Backend);
    headers["Accept"] = json!("application/json");
    headers
}

fn absolute_time(value: &Value) -> Option<i64> {
    if let Some(date) = value.as_str().and_then(|value| {
        time::OffsetDateTime::parse(value, &time::format_description::well_known::Rfc3339).ok()
    }) {
        return i64::try_from(date.unix_timestamp_nanos().div_euclid(1_000_000)).ok();
    }
    let at = value
        .as_i64()
        .or_else(|| value.as_str()?.trim().parse().ok())?;
    match at {
        ..=0 => None,
        1..100_000_000_000 => at.checked_mul(1000),
        _ => Some(at),
    }
}

/// ChatGPT Plus/Pro subscription end time from `/subscriptions` (not present on `/wham/usage`).
fn subscription_info(access: &str, account: &str) -> Option<Value> {
    let url = format!("{}?account_id={account}", client::SUBSCRIPTIONS_URL);
    let report = http::open("GET", &url, headers(access, account), None)
        .ok()?
        .json()
        .ok()?;
    let plan = text(
        &report,
        &[
            "plan_type",
            "subscription_plan",
            "account_plan_type",
            "planType",
        ],
    );
    let expire_at = ["active_until", "expires_at", "renews_at", "next_renewal_at"]
        .into_iter()
        .find_map(|key| absolute_time(report.get(key)?));
    let will_renew = report
        .get("will_renew")
        .or_else(|| report.get("willRenew"))
        .and_then(Value::as_bool);
    if plan.is_empty() && expire_at.is_none() && will_renew.is_none() {
        return None;
    }
    let mut info = json!({});
    if !plan.is_empty() {
        info["planName"] = json!(plan);
    }
    if let Some(at) = expire_at {
        info["expireAt"] = json!(at);
    }
    if let Some(flag) = will_renew {
        info["willRenew"] = json!(flag);
    }
    Some(info)
}

fn merge_subscription(report: &mut Value, extra: Option<Value>) {
    let Some(extra) = extra else {
        return;
    };
    let mut subscription = match report.get("subscription") {
        Some(value) if value.is_object() => value.clone(),
        _ => json!({}),
    };
    for key in ["planName", "expireAt", "willRenew"] {
        if let Some(value) = extra.get(key) {
            if key == "planName"
                && subscription
                    .get("planName")
                    .and_then(Value::as_str)
                    .is_some_and(|plan| !plan.is_empty())
            {
                continue;
            }
            subscription[key] = value.clone();
        }
    }
    if subscription
        .as_object()
        .is_some_and(|object| !object.is_empty())
    {
        report["subscription"] = subscription;
    }
}

pub fn query() -> Result<Value> {
    let mut credentials = auth::credentials(false)?;
    let report = auth::read_json(&mut credentials, client::USAGE_URL, |login| {
        Ok(headers(login.token, login.account))
    })?;
    let login = client::login(&credentials)?;
    let subscription = subscription_info(login.token, login.account);
    let current = sdk::account()?;
    if current["secret"]["accessToken"] != credentials["accessToken"]
        || current["secret"]["identity"] != credentials["identity"]
    {
        return Err(Error::http(409, "查询 Codex 额度时账号凭据已更新，请重试"));
    }
    let mut parsed = parse(&report)?;
    merge_subscription(&mut parsed, subscription);
    // Read-only activation status, added only when a 5-hour window exists so
    // accounts without one keep the original usage response shape.
    if let Some(activation) = activation_summary(&report) {
        parsed["activation"] = activation;
    }
    Ok(parsed)
}

fn activation_summary(report: &Value) -> Option<Value> {
    let window = five_hour(report)?;
    let ledger = crate::activate::read_ledger().unwrap_or(Value::Null);
    let mut summary = json!({
        "windowResetsAt": window.resets_at,
        "usedPercent": window.used_percent,
        "remainingPercent": window.remaining_percent,
        "exhausted": window.exhausted(),
    });
    if let Some(state) = ledger.get("state") {
        summary["state"] = state.clone();
    }
    if let Some(at) = ledger.get("activatedAt") {
        summary["lastActivatedAt"] = at.clone();
    }
    if let Some(at) = ledger.get("activatedWindowResetsAt") {
        summary["activatedWindowResetsAt"] = at.clone();
    }
    Some(summary)
}

/// One 5-hour allowance window reading.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Window {
    pub used_percent: f64,
    pub remaining_percent: f64,
    pub resets_at: Option<i64>,
}

impl Window {
    pub fn exhausted(self) -> bool {
        self.remaining_percent <= 0.0
    }
}

/// Read the raw `/wham/usage` payload, replaying once after an explicit 401
/// exactly like `query` does.
pub fn read_raw(credentials: &mut Value) -> Result<Value> {
    auth::read_json(credentials, client::USAGE_URL, |login| {
        Ok(headers(login.token, login.account))
    })
}

fn window_seconds(raw: &Value) -> Option<f64> {
    number(raw.get("limit_window_seconds"))
        .or_else(|| number(raw.get("window_minutes")).map(|minutes| minutes * 60.0))
}

fn window_row(raw: &Value) -> Option<Window> {
    let used = number(raw.get("used_percent")).filter(|used| *used >= 0.0)?;
    Some(Window {
        used_percent: used,
        remaining_percent: (100.0 - used).clamp(0.0, 100.0),
        resets_at: reset(raw),
    })
}

/// Locate the 5-hour (18000s) window in a raw `/wham/usage` payload.
/// Returns `None` when the account has no 5-hour window (weekly-only or
/// enterprise plans), so callers can skip instead of guessing.
pub fn five_hour(report: &Value) -> Option<Window> {
    let mut rows: Vec<&Value> = Vec::new();
    if let Some(rate) = report.get("rate_limit") {
        for field in ["primary_window", "secondary_window"] {
            if let Some(window) = rate.get(field) {
                rows.push(window);
            }
        }
    }
    for rate in report
        .get("additional_rate_limits")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let data = rate.get("rate_limit").unwrap_or(rate);
        for field in ["primary_window", "secondary_window"] {
            if let Some(window) = data.get(field) {
                rows.push(window);
            }
        }
    }
    rows.into_iter().find_map(|raw| {
        let seconds = window_seconds(raw)?;
        ((seconds - 18_000.0).abs() < 0.5)
            .then(|| window_row(raw))
            .flatten()
    })
}

/// Host `admin.action` → `quota.sources` wallet breakdown from a usage report.
pub fn sources(report: &Value) -> Value {
    report
        .get("quotaSources")
        .filter(|value| value.is_array())
        .cloned()
        .unwrap_or_else(|| json!([]))
}

fn text<'a>(value: &'a Value, fields: &[&str]) -> &'a str {
    fields
        .iter()
        .filter_map(|field| value.get(*field)?.as_str())
        .map(str::trim)
        .find(|value| !value.is_empty())
        .unwrap_or_default()
}

fn number(value: Option<&Value>) -> Option<f64> {
    let value = value?;
    value
        .as_f64()
        .or_else(|| value.as_str()?.trim().parse().ok())
        .filter(|number| number.is_finite())
}

fn reset(window: &Value) -> Option<i64> {
    ["reset_at", "resets_at", "resetAt"]
        .into_iter()
        .find_map(|key| absolute_time(window.get(key)?))
        .or_else(|| {
            [
                "reset_after_seconds",
                "resets_in_seconds",
                "retry_after_seconds",
            ]
            .into_iter()
            .find_map(|key| {
                let seconds = number(window.get(key))?;
                if !(0.0..=31_536_000.0).contains(&seconds) {
                    return None;
                }
                sdk::now().checked_add((seconds * 1000.0) as i64)
            })
        })
}

fn window_name(seconds: Option<f64>, fallback: &str) -> (String, String) {
    match seconds {
        Some(18_000.0) => ("5 小时".into(), "5h".into()),
        Some(604_800.0) => ("每周".into(), "weekly".into()),
        Some(seconds) if seconds >= 86_400.0 && seconds % 86_400.0 == 0.0 => {
            (format!("{} 天", seconds / 86_400.0), fallback.into())
        }
        Some(seconds) if seconds >= 3600.0 && seconds % 3600.0 == 0.0 => {
            (format!("{} 小时", seconds / 3600.0), fallback.into())
        }
        _ => (
            if fallback == "primary" {
                "主要额度窗口"
            } else {
                "次要额度窗口"
            }
            .into(),
            fallback.into(),
        ),
    }
}

fn add_window(
    key: &str,
    prefix: &str,
    raw: &Value,
    model: Option<&str>,
    windows: &mut Vec<Value>,
    wallets: &mut Vec<Value>,
    sources: &mut Vec<Value>,
) {
    if !raw.is_object() {
        return;
    }
    let seconds = number(raw.get("limit_window_seconds"))
        .or_else(|| number(raw.get("window_minutes")).map(|minutes| minutes * 60.0));
    let (label, window) = window_name(seconds, key);
    let label = if prefix.is_empty() {
        label
    } else {
        format!("{prefix} · {label}")
    };
    let id = if prefix.is_empty() {
        key.to_string()
    } else {
        format!("{prefix}:{key}")
    };
    let used = number(raw.get("used_percent")).filter(|used| *used >= 0.0);
    let remaining = used.map(|used| (100.0 - used).clamp(0.0, 100.0));
    let resets_at = reset(raw);
    let mut row = json!({ "key": id, "label": label, "window": window });
    if let Some(seconds) = seconds {
        row["windowSeconds"] = json!(seconds);
    }
    if let Some(used) = used {
        row["usedPercent"] = json!(used);
    }
    if let Some(remaining) = remaining {
        row["remainingPercent"] = json!(remaining);
        row["view"] = json!(format!("剩 {:.1}%", remaining));
        wallets.push(json!({ "type": id, "displayName": label, "balance": remaining, "unit": "%", "resetsAt": resets_at }));
    }
    if let Some(resets_at) = resets_at {
        row["resetsAt"] = json!(resets_at);
    }
    windows.push(row);
    let mut source = json!({ "id": format!("window:{id}"), "provider": PROVIDER, "label": label,
        "unit": "%", "remainingPercent": remaining });
    if let Some(resets_at) = resets_at {
        source["resetsAt"] = json!(resets_at);
    }
    if let Some(model) = model {
        source["models"] = json!([model]);
    }
    sources.push(source);
}

fn workspace_overage_open(raw: &Value, plan: &str, credits: Option<&Value>) -> bool {
    // Magpie codexWorkspacePlans / codexReservePlans：保留 reserve 实验的两种套餐例外。
    let workspace = matches!(
        plan,
        "free_workspace"
            | "self_serve_business_usage_based"
            | "business"
            | "ent26"
            | "enterprise_cbp_automation"
            | "enterprise_cbp_trial"
            | "enterprise_cbp_usage_based"
            | "enterprise_cbp_view_only"
            | "enterprise"
            | "hc"
            | "finserv"
            | "law"
            | "sci"
            | "education"
            | "edu"
            | "edu_plus"
            | "edu_pro"
            | "quorum"
            | "k12"
    );
    workspace
        && credits
            .and_then(|credits| credits.get("overage_limit_reached"))
            .and_then(Value::as_bool)
            == Some(false)
        && raw
            .pointer("/spend_control/reached")
            .and_then(Value::as_bool)
            != Some(true)
        && raw
            .pointer("/rate_limit_reached_type/type")
            .and_then(Value::as_str)
            .is_none_or(|reason| reason == "rate_limit_reached")
}

fn parse(raw: &Value) -> Result<Value> {
    // Subscription windows are primary; purchased credits can still keep the account usable.
    if !raw.is_object()
        || (!raw.get("rate_limit").is_some_and(Value::is_object)
            && !raw.get("credits").is_some_and(Value::is_object)
            && text(raw, &["plan_type"]).is_empty())
    {
        return Err(Error::http(
            502,
            "Codex 没有返回可识别的额度数据，未把未知额度记为零",
        ));
    }
    let plan = text(raw, &["plan_type"]);
    let mut windows = Vec::new();
    let mut wallets = Vec::new();
    let mut sources = Vec::new();
    if let Some(rate) = raw.get("rate_limit") {
        for (key, field) in [
            ("primary", "primary_window"),
            ("secondary", "secondary_window"),
        ] {
            if let Some(window) = rate.get(field) {
                add_window(
                    key,
                    "",
                    window,
                    None,
                    &mut windows,
                    &mut wallets,
                    &mut sources,
                );
            }
        }
    }
    let available = windows
        .iter()
        .filter_map(|window| window.get("remainingPercent").and_then(Value::as_f64))
        .reduce(f64::min);
    let credits = raw.get("credits").filter(|credits| credits.is_object());
    let credit_balance = credits
        .and_then(|credits| number(credits.get("balance")))
        .filter(|balance| *balance >= 0.0);
    let unlimited = credits
        .and_then(|credits| credits.get("unlimited"))
        .and_then(Value::as_bool)
        == Some(true);
    let has_credits = credits
        .and_then(|credits| credits.get("has_credits"))
        .and_then(Value::as_bool)
        == Some(true);
    // Host credit-detail popover (subscriptionLine / expireAt) only opens when
    // usage.credits is a non-empty array — wallets alone are not enough.
    let mut credit_rows = Vec::new();
    if let Some(balance) = credit_balance {
        wallets.push(json!({ "type": "credits", "displayName": "额外点数", "balance": balance, "unit": "credits" }));
        let mut row = json!({ "name": "额外点数", "remain": balance, "unit": "credits" });
        if unlimited {
            row["unlimited"] = json!(true);
        }
        credit_rows.push(row);
    } else if unlimited {
        credit_rows.push(json!({ "name": "额外点数", "unlimited": true, "unit": "credits" }));
    } else if credits.is_some() {
        // Still emit a zero row so the host can surface subscription.expireAt.
        credit_rows.push(json!({ "name": "额外点数", "remain": 0.0, "unit": "credits" }));
    }
    if credits.is_some() {
        sources.push(
            json!({ "id": "credits", "provider": PROVIDER, "label": "额外点数", "unit": "credits",
            "remaining": credit_balance, "unlimited": unlimited }),
        );
    }
    let additional = raw.get("additional_rate_limits").and_then(Value::as_array);
    for rate in additional.into_iter().flatten() {
        let label = text(rate, &["limit_name", "metered_feature", "name"]);
        if label.is_empty() {
            continue;
        }
        let data = rate.get("rate_limit").unwrap_or(rate);
        let model = data.get("model").and_then(Value::as_str);
        for (key, field) in [
            ("primary", "primary_window"),
            ("secondary", "secondary_window"),
        ] {
            if let Some(window) = data.get(field) {
                add_window(
                    key,
                    label,
                    window,
                    model,
                    &mut windows,
                    &mut wallets,
                    &mut sources,
                );
            }
        }
    }
    // 100% 订阅窗口不代表整个账号不可用：credits / 工作区超额可能仍可服务。
    let can_spend_credits =
        unlimited || has_credits && credit_balance.is_none_or(|balance| balance > 0.0);
    let overage_open = workspace_overage_open(raw, plan, credits);
    let mut report = json!({ "available": if can_spend_credits || overage_open { None } else { available },
        "unit": "%", "windows": windows, "wallets": wallets, "quotaSources": sources,
        "credits": credit_rows,
        "subscription": if plan.is_empty() { Value::Null } else { json!({ "planName": plan }) },
        "unlimited": unlimited, "allowed": raw.pointer("/rate_limit/allowed").and_then(Value::as_bool),
        "hasCredits": has_credits, "creditsBalance": credit_balance });
    if can_spend_credits {
        report["availableView"] = json!(if unlimited {
            "额外点数不限量"
        } else {
            "订阅窗口之外仍有额外点数"
        });
    }
    if let Some(count) = raw
        .pointer("/rate_limit_reset_credits/available_count")
        .and_then(Value::as_u64)
    {
        report["resetCreditsAvailable"] = json!(count);
    }
    report["raw"] = json!({ "plan_type": plan, "rate_limit": raw.get("rate_limit"), "credits": credits,
        "spend_control": raw.get("spend_control"), "rate_limit_reached_type": raw.get("rate_limit_reached_type"),
        "rate_limit_reset_credits": raw.get("rate_limit_reset_credits"),
        "additional_rate_limits": raw.get("additional_rate_limits") });
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_subscription_and_quota_timestamps_in_milliseconds() {
        assert_eq!(
            absolute_time(&json!("2026-11-26T08:00:00.125+08:00")),
            Some(1_795_651_200_125)
        );
        assert_eq!(absolute_time(&json!("1795651200")), Some(1_795_651_200_000));
        assert_eq!(
            absolute_time(&json!(1795651200000_i64)),
            Some(1_795_651_200_000)
        );
        assert_eq!(absolute_time(&json!("unknown")), None);
    }

    #[test]
    fn formats_allowance_windows_and_reset_times() {
        let report = parse(&json!({
            "plan_type": "plus",
            "rate_limit": {
                "allowed": true,
                "primary_window": {"used_percent": "25", "limit_window_seconds": 18000, "reset_at": 1800000000},
                "secondary_window": {"used_percent": 60, "limit_window_seconds": 604800, "reset_at": 1800100000000_i64}
            }
        })).unwrap();
        assert_eq!(report["available"], json!(40.0));
        assert_eq!(report["windows"][0]["window"], "5h");
        assert_eq!(report["windows"][1]["window"], "weekly");
        assert_eq!(report["wallets"][0]["resetsAt"], 1800000000000_i64);
        assert_eq!(report["quotaSources"][0]["provider"], PROVIDER);
    }

    #[test]
    fn credits_keep_account_available_when_windows_are_exhausted() {
        let report = parse(&json!({
            "rate_limit": {"primary_window": {"used_percent": 100, "limit_window_seconds": 18000}},
            "credits": {"has_credits": true, "unlimited": false, "balance": "12.5"}
        }))
        .unwrap();
        assert!(report["available"].is_null());
        assert_eq!(report["windows"][0]["remainingPercent"], json!(0.0));
        assert_eq!(report["creditsBalance"], json!(12.5));
        assert_eq!(report["wallets"][1]["unit"], "credits");
        assert_eq!(report["credits"][0]["name"], "额外点数");
        assert_eq!(report["credits"][0]["remain"], json!(12.5));
        assert_eq!(report["availableView"], "订阅窗口之外仍有额外点数");
    }

    #[test]
    fn emits_zero_credit_row_so_host_can_show_subscription_line() {
        let report = parse(&json!({
            "plan_type": "plus",
            "rate_limit": {"primary_window": {"used_percent": 97, "limit_window_seconds": 18000}},
            "credits": {"has_credits": false, "unlimited": false, "balance": 0}
        }))
        .unwrap();
        assert_eq!(report["credits"][0]["remain"], json!(0.0));
        assert_eq!(report["credits"][0]["name"], "额外点数");
    }

    #[test]
    fn clamps_allowance_boundaries_without_accepting_negative_usage() {
        let report = parse(&json!({
            "rate_limit": {
                "primary_window": {"used_percent": 0, "limit_window_seconds": 18000},
                "secondary_window": {"used_percent": 125, "limit_window_seconds": 604800}
            },
            "additional_rate_limits": [{
                "limit_name": "invalid",
                "rate_limit": {"primary_window": {"used_percent": -1}}
            }]
        }))
        .unwrap();
        assert_eq!(report["windows"][0]["remainingPercent"], json!(100.0));
        assert_eq!(report["windows"][1]["remainingPercent"], json!(0.0));
        assert!(report["windows"][2].get("remainingPercent").is_none());
        assert_eq!(report["available"], json!(0.0));
    }

    #[test]
    fn exhausted_windows_need_usable_credits_or_unlimited_access() {
        let zero = parse(&json!({
            "rate_limit": {"primary_window": {"used_percent": 100}},
            "credits": {"has_credits": true, "unlimited": false, "balance": 0}
        }))
        .unwrap();
        assert_eq!(zero["available"], json!(0.0));
        assert!(zero.get("availableView").is_none());

        let unlimited = parse(&json!({
            "rate_limit": {"primary_window": {"used_percent": 100}},
            "credits": {"has_credits": true, "unlimited": true, "balance": 0}
        }))
        .unwrap();
        assert!(unlimited["available"].is_null());
        assert_eq!(unlimited["availableView"], "额外点数不限量");
    }

    #[test]
    fn leaves_missing_allowance_unknown() {
        assert!(parse(&json!({})).is_err());
        let report = parse(&json!({"plan_type": "plus"})).unwrap();
        assert!(report["available"].is_null());
        assert!(report["windows"].as_array().unwrap().is_empty());
    }

    #[test]
    fn rejects_null_allowance_containers() {
        for raw in [
            json!({"rate_limit": null}),
            json!({"credits": null}),
            json!({"plan_type": null}),
        ] {
            assert!(parse(&raw).is_err(), "accepted unrecognized payload: {raw}");
        }
    }

    #[test]
    fn merges_subscription_expiry() {
        let mut report = parse(&json!({
            "plan_type": "plus",
            "rate_limit": {"primary_window": {"used_percent": 10, "limit_window_seconds": 18000}}
        }))
        .unwrap();
        merge_subscription(
            &mut report,
            Some(json!({
                "planName": "plus",
                "expireAt": 1800000000000_i64,
                "willRenew": true
            })),
        );
        assert_eq!(report["subscription"]["planName"], "plus");
        assert_eq!(report["subscription"]["expireAt"], 1800000000000_i64);
        assert_eq!(report["subscription"]["willRenew"], true);
    }
}
