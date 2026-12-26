//! 原生WorkBuddy两区共用的错误码事实，国际包独立保存分类与冷却状态；不借用国内额度。
use super::util;
use agent2api_wasm_sdk::{self as sdk, json, Error, Value};

/// 上游「内容/通道拦截」的带横杠业务码文本（等同 11128）；用 `\u{2D}` 防止误改写为减号或范围符。
const CHANNEL_REFUSED_CODE: &str = "11\u{2D}128";

fn parse_code(value: &Value) -> Option<i64> {
    util::integer(value).or_else(|| {
        (value.as_str().map(str::trim) == Some(CHANNEL_REFUSED_CODE)).then_some(11_128)
    })
}

pub fn code(value: &Value) -> Option<i64> {
    business(value, 6)
        .and_then(|v| parse_code(&v["code"]))
        .or_else(|| parse_code(&value["code"]))
}
fn business(value: &Value, depth: usize) -> Option<&Value> {
    if depth == 0 {
        return None;
    }
    if parse_code(&value["code"]).is_some_and(|code| code >= 1000) {
        return Some(value);
    }
    [
        value.get("data"),
        value.get("error"),
        value.pointer("/response/data"),
    ]
    .into_iter()
    .flatten()
    .find_map(|v| business(v, depth - 1))
}
fn node_message(value: &Value) -> Option<&str> {
    ["message", "msg", "displayMsg", "error_description"]
        .iter()
        .find_map(|key| value[*key].as_str().filter(|s| !s.trim().is_empty()))
        .or_else(|| value.pointer("/error/message").and_then(Value::as_str))
        .or_else(|| value["error"].as_str().filter(|s| !s.trim().is_empty()))
}
pub fn message(value: &Value) -> &str {
    business(value, 6)
        .and_then(node_message)
        .or_else(|| node_message(value))
        .or_else(|| value.as_str())
        .unwrap_or("上游未返回错误说明")
}
pub fn failed(status: u16, value: &Value) -> bool {
    if let Some(raw) = value.get("code").filter(|raw| !raw.is_null()) {
        // 业务码只能是整数，0.5不能向下取整成成功0。
        if util::number(raw).is_none_or(|code| code.fract() != 0.0) {
            return true;
        }
    }
    !(200..300).contains(&status)
        || code(value).is_some_and(|code| code != 0)
        || value.get("error").is_some_and(|error| !error.is_null())
}
fn rate_limited(body: &Value) -> bool {
    let message = message(body).to_ascii_lowercase();
    [
        "rate limit",
        "rate-limiting",
        "rate-limited",
        "too many requests",
        "请求过于频繁",
        "限流",
    ]
    .iter()
    .any(|part| message.contains(part))
}
fn restricted(body: &Value) -> bool {
    let text = message(body).to_ascii_lowercase();
    code(body) == Some(11140)
        && [
            "request illegal",
            "account has been restricted",
            "unusual activity",
            "账号存在异常行为",
        ]
        .iter()
        .any(|s| text.contains(s))
}
pub fn channel_rejected(body: &Value) -> bool {
    let text = message(body).to_ascii_lowercase();
    [
        "first message is not system",
        "conversation id missing",
        "channel verification",
        "not sent from an official client",
        "unapproved channel",
        "illegal api invocation",
        "渠道校验",
        "不是官方客户端",
        "非官方客户端",
    ]
    .iter()
    .any(|part| text.contains(part))
        || code(body) == Some(11128) && text.contains("request illegal")
}
fn transient(code: Option<i64>) -> bool {
    matches!(code, Some(14003 | 6001 | 6002 | 6005 | 6006))
}
fn exhausted(code: Option<i64>) -> bool {
    matches!(code, Some(14001 | 14012 | 14013 | 14014 | 14018 | 14019))
}
fn next_day() -> i64 {
    (sdk::now() + 28_800_000)
        .div_euclid(86_400_000)
        .saturating_add(1)
        .saturating_mul(86_400_000)
        .saturating_sub(28_800_000)
}
pub fn clean(message: &str, secrets: &[&str]) -> String {
    let mut message = message.to_string();
    let mut secrets: Vec<_> = secrets.iter().copied().filter(|s| !s.is_empty()).collect();
    secrets.sort_by_key(|s| std::cmp::Reverse(s.len()));
    for secret in secrets {
        message = message.replace(secret, "[已隐藏]");
    }
    message.chars().take(2000).collect()
}
fn classified(status: u16, body: &Value, secrets: &[&str]) -> Value {
    let code = code(body);
    let raw = message(body);
    let message = clean(&format!("上游返回 {status}：{raw}"), secrets);
    if status == 401 || code == Some(12153) {
        return json!({ "kind": "token_expired", "message": message });
    }
    if restricted(body)
        || channel_rejected(body)
        || matches!(
            code,
            Some(14015 | 14016 | 14017 | 11115 | 11101 | 11133 | 11158)
        )
    {
        return json!({ "kind": "fatal", "status": status.max(400), "message": message, "upstream_code": code });
    }
    let blocked = code == Some(11128)
        || body["providerCode"] == "workbuddy_content_blocked"
        || [
            "blocked by security policy",
            "unapproved channel",
            "illegal api invocation",
        ]
        .iter()
        .any(|s| raw.to_ascii_lowercase().contains(s));
    if blocked {
        return json!({ "kind": "content_blocked", "status": status.max(400), "message": message, "upstream_code": code });
    }
    if status == 402
        || exhausted(code)
        || status == 429
        || rate_limited(body)
        || matches!(code, Some(6000..=6008 | 14003 | 10105))
    {
        let now = sdk::now();
        let parsed = body["resetAt"]
            .as_i64()
            .or_else(|| body["reset_at"].as_i64())
            .filter(|at| *at > now)
            .unwrap_or_else(|| super::quota_reset::parse_quota_reset_at(raw));
        let reset = if parsed > now {
            Some(parsed)
        } else if status == 402 || exhausted(code) {
            Some(next_day())
        } else if transient(code) {
            Some(now.saturating_add(30_000))
        } else if code == Some(10105) {
            Some(now.saturating_add(60_000))
        } else {
            None
        };
        return json!({ "kind": "quota_limited", "status": if status == 402 { 402 } else { 429 }, "message": message, "upstream_code": code, "reset_at": reset });
    }
    json!({ "kind": "fatal", "status": if (400..600).contains(&status) { status } else { 502 }, "message": message, "upstream_code": code })
}
pub fn classify(status: u16, body: &Value) -> Value {
    classified(status, body, &[])
}
pub fn upstream(status: u16, body: &Value, secrets: &[&str]) -> Error {
    let class = classified(status, body, secrets);
    let status = if class["kind"] == "token_expired" {
        401
    } else {
        class["status"].as_u64().unwrap_or(502) as u16
    };
    let mut error = Error::http(
        status,
        class["message"].as_str().unwrap_or("WorkBuddy 请求失败"),
    )
    .with_code(if class["kind"] == "content_blocked" {
        "workbuddy_content_blocked"
    } else {
        "workbuddy_upstream"
    });
    error.upstream_code = code(body);
    error.reset_at = class["reset_at"].as_i64();
    error
}
pub fn is_refresh_revoked_text(status: u16, code: Option<i64>, text: &str) -> bool {
    if !(matches!(status, 400 | 401 | 403) || code == Some(12153)) {
        return false;
    }
    let lower = text.to_ascii_lowercase();
    [
        "invalid_grant",
        "revoked",
        "offline user session not found",
        "session not found",
        "session expired",
        "session is not active",
        "session inactive",
        "invalid session",
        "refresh token expired",
        "refresh_token_expired",
        "refresh token is expired",
        "refresh token invalid",
        "invalid refresh token",
        "refresh token not found",
        "token expired",
        "token is expired",
        "expired token",
        "token invalid",
        "invalid token",
        "token is not active",
        "token not active",
        "刷新令牌已失效",
        "刷新令牌已过期",
        "刷新令牌无效",
        "刷新凭据已失效",
        "刷新凭据已过期",
        "登录已失效",
        "登录状态已失效",
        "会话已过期",
        "会话已失效",
        "会话不存在",
        "已被吊销",
        "已被撤销",
        "请重新登录",
    ]
    .iter()
    .any(|marker| lower.contains(marker))
}
fn refresh_error_text(body: &Value) -> String {
    let mut parts = Vec::new();
    let primary = message(body);
    if !primary.is_empty() && primary != "上游未返回错误说明" {
        parts.push(primary);
    }
    for node in business(body, 6).into_iter().chain(std::iter::once(body)) {
        for key in ["message", "msg", "displayMsg", "error_description", "detail"] {
            if let Some(text) = node
                .get(key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                if !parts.contains(&text) {
                    parts.push(text);
                }
            }
        }
        if let Some(text) = node
            .get("error")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if !parts.contains(&text) {
                parts.push(text);
            }
        }
        if let Some(text) = node
            .pointer("/error/message")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if !parts.contains(&text) {
                parts.push(text);
            }
        }
    }
    parts.join(" ")
}
pub fn is_refresh_token_revoked(status: u16, body: &Value) -> bool {
    is_refresh_revoked_text(status, code(body), &refresh_error_text(body))
}
pub fn refresh_upstream(status: u16, body: &Value, secrets: &[&str]) -> Error {
    let mut error = upstream(status, body, secrets);
    if is_refresh_token_revoked(status, body) {
        error.status = Some(401);
        error.code = Some("refresh_token_expired".into());
    }
    error
}
pub fn policy(status: u16, body: &Value) -> Value {
    let code = code(body);
    if restricted(body) {
        return json!({ "stop": false, "suspendAccount": true, "reason": "WorkBuddy已限制该账号，请向官方申诉；重新登录通常不能解除限制" });
    }
    let account_state =
        matches!(code, Some(14015 | 14016 | 14017 | 10105)) || status == 402 || exhausted(code);
    if account_state {
        let reset = classify(status, body)["reset_at"]
            .as_i64()
            .filter(|at| *at > sdk::now());
        return json!({ "accountCooldownUntil": reset.unwrap_or_else(|| {
            if status == 402 || exhausted(code) { next_day() } else { sdk::now().saturating_add(60_000) }
        }), "reason": clean(message(body), &[]) });
    }
    Value::Null
}
pub fn retry(_status: u16, _body: &Value, _attempt: usize, _budget: usize) -> Value {
    json!({ "action": "default" })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hyphenated_11_128_code_respects_content_and_channel_rules() {
        let content_body = json!({ "code": "0", "data": { "code": "11-128", "msg": "blocked by security policy" } });
        assert_eq!(code(&content_body), Some(11_128));
        assert!(failed(200, &content_body));
        let class = classify(400, &content_body);
        assert_eq!(class["kind"], "content_blocked");
        assert_eq!(class["upstream_code"], 11_128);

        let rejected_body = json!({ "code": "11-128", "msg": "request illegal" });
        assert!(channel_rejected(&rejected_body));
        let fatal_class = classify(400, &rejected_body);
        assert_eq!(fatal_class["kind"], "fatal");
        assert_eq!(fatal_class["upstream_code"], 11_128);
    }

    #[test]
    fn refresh_upstream_marks_confirmed_revocation_as_refresh_token_expired() {
        let revoked = json!({
            "code": 12153,
            "message": "12153:refresh token failed:idsvc token: invalid_grant: refresh token revoked (http 401)"
        });
        let err = refresh_upstream(401, &revoked, &[]);
        assert_eq!(err.status, Some(401));
        assert_eq!(err.code.as_deref(), Some("refresh_token_expired"));
        assert_eq!(err.upstream_code, Some(12153));

        let offline = json!({
            "code": 12153,
            "msg": "refresh token failed:idsvc token: invalid_grant: Offline user session not found"
        });
        let err = refresh_upstream(200, &offline, &[]);
        assert_eq!(err.status, Some(401));
        assert_eq!(err.code.as_deref(), Some("refresh_token_expired"));
        assert_eq!(err.upstream_code, Some(12153));

        let oauth = json!({
            "error": "invalid_grant",
            "error_description": "refresh token revoked"
        });
        let err = refresh_upstream(401, &oauth, &[]);
        assert_eq!(err.status, Some(401));
        assert_eq!(err.code.as_deref(), Some("refresh_token_expired"));
        assert!(err.message.contains("refresh token revoked"));
    }

    #[test]
    fn refresh_upstream_keeps_transient_12153_and_ordinary_401_as_workbuddy_upstream() {
        let transient = json!({
            "code": 12153,
            "message": "refresh token failed: upstream gateway timeout"
        });
        let err = refresh_upstream(401, &transient, &[]);
        assert_eq!(err.status, Some(401));
        assert_eq!(err.code.as_deref(), Some("workbuddy_upstream"));
        assert_eq!(err.upstream_code, Some(12153));

        let bare = json!({ "code": 12153, "message": "refresh token failed" });
        assert_eq!(
            refresh_upstream(401, &bare, &[]).code.as_deref(),
            Some("workbuddy_upstream")
        );

        let gateway_503 = json!({ "message": "token expired" });
        assert_eq!(
            refresh_upstream(503, &gateway_503, &[]).code.as_deref(),
            Some("workbuddy_upstream")
        );

        let ordinary_401 = json!({ "code": 12153, "message": "token expired" });
        let err = upstream(401, &ordinary_401, &[]);
        assert_eq!(err.status, Some(401));
        assert_eq!(err.code.as_deref(), Some("workbuddy_upstream"));
    }
}
