//! 业务错误分类：认证、200114 模型服务受限、边缘防火墙 403、积分不足、60 秒窗口限流与内容策略；HTTP 200 信封也检查。

use super::util;
use agent2api_wasm_sdk::{self as sdk, json, Error, Value};

pub const CODE_MODEL_SERVICE_DENIED: &str = "raccoon_model_service_denied";
pub const CODE_EDGE_403: &str = "raccoon_edge_403";
pub const UPSTREAM_MODEL_SERVICE_DENIED: i64 = 200_114;

const DEFAULT_FALLBACK_MESSAGE: &str = "上游未返回错误说明";
const DEFAULT_MODEL_SERVICE_MESSAGE: &str = "当前请求无权访问模型服务";
const EDGE_403_HINT: &str = "出口 IP 或请求触发上游防火墙拦截（HTTP 403";
const MODEL_SERVICE_HINT: &str = "上游已限制该账号的模型服务访问，非登录过期，刷新凭据无法解除";

pub fn code(body: &Value) -> Option<i64> {
    body.get("code")
        .and_then(util::integer)
        .or_else(|| body.pointer("/error/code").and_then(util::integer))
        .or_else(|| body.get("upstreamCode").and_then(util::integer))
        .or_else(|| body.get("upstream_code").and_then(util::integer))
}

fn code_text(body: &Value) -> String {
    body.get("code")
        .or_else(|| body.pointer("/error/code"))
        .map(util::js)
        .unwrap_or_default()
        .to_ascii_lowercase()
}

fn provider_code(body: &Value) -> Option<&str> {
    [
        body.get("providerCode"),
        body.get("provider_code"),
        body.get("code"),
    ]
    .into_iter()
    .flatten()
    .filter_map(Value::as_str)
    .map(str::trim)
    .find(|value| value.starts_with("raccoon_"))
}

pub fn message(body: &Value) -> String {
    if let Some(text) = body.as_str().map(str::trim).filter(|text| !text.is_empty()) {
        return text.to_string();
    }
    ["/message", "/msg", "/error/message", "/error"]
        .iter()
        .find_map(|path| {
            body.pointer(path)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|text| !text.is_empty())
        })
        .unwrap_or(DEFAULT_FALLBACK_MESSAGE)
        .to_string()
}

pub fn authentication(body: &Value) -> bool {
    matches!(code(body), Some(200_001 | 200_003 | 200_009))
        || code_text(body) == "authorization_verify_error"
        || message(body).contains("authorization_verify_error")
}

pub fn is_model_service_denied(body: &Value) -> bool {
    provider_code(body) == Some(CODE_MODEL_SERVICE_DENIED)
        || code(body) == Some(UPSTREAM_MODEL_SERVICE_DENIED)
}

fn looks_like_html(text: &str) -> bool {
    let lower: String = text.chars().take(1024).collect::<String>().to_ascii_lowercase();
    [
        "<!doctype",
        "<html",
        "<head",
        "<body",
        "<title",
        "<script",
        "<style",
        "<center",
        "<h1",
        "<div",
        "<p>",
        "<hr",
    ]
    .iter()
    .any(|marker| lower.contains(marker))
}

fn strip_tag_block(text: &str, tag: &str) -> String {
    let open = format!("<{tag}");
    let close = format!("</{tag}>");
    let lower = text.to_ascii_lowercase();
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0;
    while cursor < text.len() {
        let Some(rel_start) = lower[cursor..].find(&open) else {
            out.push_str(&text[cursor..]);
            break;
        };
        let start = cursor + rel_start;
        out.push_str(&text[cursor..start]);
        if let Some(rel_end) = lower[start..].find(&close) {
            cursor = start + rel_end + close.len();
            out.push(' ');
        } else {
            break;
        }
    }
    out
}

fn strip_html(text: &str) -> String {
    let bounded: String = text.trim().chars().take(16_384).collect();
    let without_scripts = strip_tag_block(&strip_tag_block(&bounded, "script"), "style");
    let mut plain = String::with_capacity(without_scripts.len());
    let mut in_tag = false;
    for ch in without_scripts.chars() {
        match ch {
            '<' => {
                in_tag = true;
                plain.push(' ');
            }
            '>' if in_tag => {
                in_tag = false;
                plain.push(' ');
            }
            _ if !in_tag => plain.push(ch),
            _ => {}
        }
    }
    plain.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn sanitize_vendor_text(raw: &str, secrets: &[&str], max_chars: usize) -> String {
    let cleaned = if looks_like_html(raw) {
        strip_html(raw)
    } else {
        raw.split_whitespace().collect::<Vec<_>>().join(" ")
    };
    let redacted = clean(&cleaned, secrets);
    redacted.chars().take(max_chars).collect()
}

fn is_edge_403_payload(status: u16, body: &Value) -> bool {
    if provider_code(body) == Some(CODE_EDGE_403) {
        return true;
    }
    if status != 403
        || provider_code(body).is_some()
        || authentication(body)
        || is_model_service_denied(body)
    {
        return false;
    }
    if body.is_null() {
        return true;
    }
    if let Some(text) = body.as_str() {
        return text.trim().is_empty() || looks_like_html(text);
    }
    if let Some(map) = body.as_object() {
        if map.is_empty() {
            return true;
        }
        if code(body).is_none() && code_text(body).is_empty() {
            let raw = message(body);
            return raw == DEFAULT_FALLBACK_MESSAGE || looks_like_html(&raw);
        }
    }
    false
}

fn is_already_model_service_message(text: &str) -> bool {
    text.contains("200114") && text.contains("模型服务") && text.contains("非登录过期")
}

fn is_already_edge_403_message(text: &str) -> bool {
    text.contains(EDGE_403_HINT) && text.contains("非登录过期")
}

fn model_service_denied_message(raw: &str, secrets: &[&str]) -> String {
    if is_already_model_service_message(raw) {
        return clean(raw, secrets);
    }
    let brief = sanitize_vendor_text(raw, secrets, 240);
    let reason = if brief.is_empty() || brief == DEFAULT_FALLBACK_MESSAGE {
        DEFAULT_MODEL_SERVICE_MESSAGE.to_string()
    } else {
        brief
    };
    format!("上游返回 403（{UPSTREAM_MODEL_SERVICE_DENIED}）：{reason}；{MODEL_SERVICE_HINT}")
}

fn edge_403_message(raw: &str, secrets: &[&str], empty_hint: Option<bool>) -> String {
    if is_already_edge_403_message(raw) {
        return clean(raw, secrets);
    }
    if let Some(empty) = empty_hint {
        let kind = if empty { "空响应" } else { "非 JSON 响应" };
        return format!(
            "出口 IP 或请求触发上游防火墙拦截（HTTP 403，{kind}），非登录过期，可尝试切换代理或稍后重试"
        );
    }
    if raw.trim().is_empty() || raw == DEFAULT_FALLBACK_MESSAGE || looks_like_html(raw) {
        let detail = if looks_like_html(raw) {
            "，非 JSON 响应"
        } else if raw.trim().is_empty() {
            "，空响应"
        } else {
            ""
        };
        return format!(
            "出口 IP 或请求触发上游防火墙拦截（HTTP 403{detail}），非登录过期，可尝试切换代理或稍后重试"
        );
    }
    let brief = sanitize_vendor_text(raw, secrets, 160);
    if brief.is_empty() || brief == DEFAULT_FALLBACK_MESSAGE {
        "出口 IP 或请求触发上游防火墙拦截（HTTP 403），非登录过期，可尝试切换代理或稍后重试"
            .to_string()
    } else {
        format!(
            "出口 IP 或请求触发上游防火墙拦截（HTTP 403，{brief}），非登录过期，可尝试切换代理或稍后重试"
        )
    }
}

pub fn edge_403_non_json(empty: bool) -> Error {
    Error::http(403, edge_403_message("", &[], Some(empty))).with_code(CODE_EDGE_403)
}

pub fn failed(status: u16, body: &Value) -> bool {
    let code = code_text(body);
    !(200..300).contains(&status)
        || !code.is_empty() && code != "0"
        || body.get("error").is_some_and(|value| !value.is_null())
        || authentication(body)
}

pub fn classify(status: u16, body: &Value) -> Value {
    classified(status, body, &[])
}

fn classified(status: u16, body: &Value, secrets: &[&str]) -> Value {
    let raw = message(body);
    let safe_raw = if looks_like_html(&raw) {
        sanitize_vendor_text(&raw, secrets, 240)
    } else {
        raw.clone()
    };
    let message = if safe_raw.starts_with("上游返回 ") {
        clean(&safe_raw, secrets)
    } else {
        clean(&format!("上游返回 {status}：{safe_raw}"), secrets)
    };
    if status == 401 || authentication(body) {
        return json!({ "kind": "token_expired", "message": message });
    }
    if is_model_service_denied(body) {
        return json!({
            "kind": "fatal",
            "status": 403,
            "message": model_service_denied_message(&raw, secrets),
            "upstream_code": code(body).or(Some(UPSTREAM_MODEL_SERVICE_DENIED)),
        });
    }
    if is_edge_403_payload(status, body) {
        let raw_for_edge = if body.is_null() {
            ""
        } else if let Some(text) = body.as_str() {
            text
        } else {
            &raw
        };
        return json!({
            "kind": "fatal",
            "status": 403,
            "message": edge_403_message(raw_for_edge, secrets, None),
            "upstream_code": code(body),
        });
    }
    let text = code_text(body);
    let lower = safe_raw.to_ascii_lowercase();
    let balance = status == 402
        || provider_code(body) == Some("raccoon_balance")
        || code(body) == Some(1_000_007)
        || ["insufficient_points", "arrearage"].contains(&text.as_str())
        || [
            "insufficient_points",
            "insufficient balance",
            "insufficient credit",
            "积分不足",
            "余额不足",
            "欠费",
        ]
        .iter()
        .any(|part| lower.contains(part));
    let quota = balance
        || text == "insufficient_quota"
        || lower.contains("insufficient quota");
    if quota || status == 429 {
        let transient = !quota
            && ([
                "rate_limit",
                "rate_limit_exceeded",
                "user_model_rate_limited",
            ]
            .contains(&text.as_str())
                || [
                    "rate limit",
                    "too many requests",
                    "请求过于频繁",
                    "频率",
                    "rpm",
                    "tpm",
                ]
                .iter()
                .any(|part| lower.contains(part)));
        let out_status = if balance { 402 } else { 429 };
        return json!({ "kind": "quota_limited", "status": out_status, "message": message, "upstream_code": code(body),
            "reset_at": body.get("resetAt").or_else(|| body.get("reset_at")).and_then(util::integer)
                .filter(|at| *at > sdk::now()).or_else(|| transient.then(|| sdk::now().saturating_add(60_000))) });
    }
    let status = if (400..600).contains(&status) {
        status
    } else {
        502
    };
    let blocked = provider_code(body) == Some("raccoon_content_blocked")
        || [
            "blocked by security policy",
            "unapproved channel",
            "illegal api invocation",
        ]
        .iter()
        .any(|part| lower.contains(part));
    json!({ "kind": if blocked { "content_blocked" } else { "fatal" }, "status": status,
        "message": if blocked { format!("{message}；内容策略拒绝，不是账号额度问题，请调整内容后重试") } else { message }, "upstream_code": code(body) })
}

fn is_token_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-' | b'~' | b'+' | b'/' | b'=')
}

fn is_jwt_segment_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-')
}

fn redact_bearer_tokens(text: &str) -> String {
    let lower = text.to_ascii_lowercase();
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0;
    while cursor < text.len() {
        let Some(rel) = lower[cursor..].find("bearer ") else {
            out.push_str(&text[cursor..]);
            break;
        };
        let start = cursor + rel;
        let token_start = start + "bearer ".len();
        let mut token_end = token_start;
        while token_end < bytes.len() && is_token_byte(bytes[token_end]) {
            token_end += 1;
        }
        if token_end.saturating_sub(token_start) >= 16 {
            out.push_str(&text[cursor..token_start]);
            out.push_str("[已隐藏]");
            cursor = token_end;
        } else {
            out.push_str(&text[cursor..token_start]);
            cursor = token_start;
        }
    }
    out
}

fn redact_jwt_tokens(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0;
    while cursor < text.len() {
        let Some(rel) = text[cursor..].find("eyJ") else {
            out.push_str(&text[cursor..]);
            break;
        };
        let start = cursor + rel;
        let mut end = start;
        let mut dot_count = 0usize;
        let mut seg_len = 0usize;
        let mut first_len = 0usize;
        let mut second_len = 0usize;
        while end < bytes.len() {
            let b = bytes[end];
            if b == b'.' {
                if dot_count == 0 {
                    first_len = seg_len;
                } else if dot_count == 1 {
                    second_len = seg_len;
                } else {
                    break;
                }
                dot_count += 1;
                seg_len = 0;
                end += 1;
            } else if is_jwt_segment_byte(b) {
                seg_len += 1;
                end += 1;
            } else {
                break;
            }
        }
        if dot_count == 1 {
            second_len = seg_len;
        }
        if dot_count >= 2 && first_len >= 8 && second_len >= 8 {
            out.push_str(&text[cursor..start]);
            out.push_str("[已隐藏]");
            cursor = end;
        } else {
            out.push_str(&text[cursor..start + 3]);
            cursor = start + 3;
        }
    }
    out
}

pub fn clean(text: &str, secrets: &[&str]) -> String {
    let mut text = text.to_string();
    let mut secrets: Vec<&str> = secrets
        .iter()
        .copied()
        .filter(|value| !value.is_empty())
        .collect();
    secrets.sort_by_key(|secret| std::cmp::Reverse(secret.len()));
    for secret in secrets {
        text = text.replace(secret, "[已隐藏]");
    }
    text = redact_bearer_tokens(&text);
    text = redact_jwt_tokens(&text);
    // 先完整脱敏再截断，否则一枚跨越截断点的长令牌会留下可识别前缀。
    text.chars().take(2000).collect()
}

pub fn upstream_reply(status: u16, payload: &Value, edge_403: bool, secrets: &[&str]) -> Error {
    if status == 403 && edge_403 && !authentication(payload) && !is_model_service_denied(payload) {
        let raw = message(payload);
        let mut error = Error::http(403, edge_403_message(&raw, secrets, None))
            .with_code(CODE_EDGE_403);
        error.upstream_code = code(payload);
        return error;
    }
    upstream(status, payload, secrets)
}

pub fn upstream(status: u16, payload: &Value, secrets: &[&str]) -> Error {
    let class = classified(status, payload, secrets);
    let kind = class["kind"].as_str().unwrap_or("fatal");
    let out_status = if kind == "token_expired" {
        401
    } else {
        class["status"].as_u64().unwrap_or(502) as u16
    };
    let error_code = match kind {
        "token_expired" => "raccoon_auth",
        "quota_limited" if out_status == 402 => "raccoon_balance",
        "quota_limited" => "raccoon_rate_limited",
        "content_blocked" => "raccoon_content_blocked",
        _ if is_model_service_denied(payload) => CODE_MODEL_SERVICE_DENIED,
        _ if is_edge_403_payload(status, payload) => CODE_EDGE_403,
        _ => "raccoon_upstream",
    };
    let mut error = Error::http(
        out_status,
        clean(
            class["message"].as_str().unwrap_or("小浣熊请求失败"),
            secrets,
        ),
    )
    .with_code(error_code);
    error.upstream_code = class["upstream_code"].as_i64().or_else(|| code(payload));
    error.reset_at = class["reset_at"].as_i64();
    error
}

pub fn image_uncertain(message: &str) -> Error {
    Error::http(
        502,
        format!("小浣熊图片结果尚未确认：{message}；未自动重新提交，以免重复消耗积分"),
    )
    .with_code("image_output_uncertain")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_200114_model_service_denied_without_auth_churn() {
        let payload = json!({
            "error": {
                "code": 200114,
                "message": "当前请求无权访问模型服务",
                "type": "invalid_request_error"
            }
        });
        let err = upstream(403, &payload, &["secret-access-token", "secret-refresh-token"]);
        assert_eq!(err.status, Some(403));
        assert_eq!(err.code.as_deref(), Some(CODE_MODEL_SERVICE_DENIED));
        assert_eq!(err.upstream_code, Some(200_114));
        assert!(err.account_semantic.is_none());
        assert!(err.message.contains("200114"));
        assert!(err.message.contains("当前请求无权访问模型服务"));
        assert!(err.message.contains("非登录过期"));
        assert!(err.message.contains("刷新凭据无法解除"));

        let classified = classify(403, &payload);
        assert_eq!(classified["kind"].as_str(), Some("fatal"));
        assert_eq!(classified["status"].as_u64(), Some(403));
        assert_eq!(classified["upstream_code"].as_i64(), Some(200_114));
        assert_eq!(classified["message"].as_str(), Some(err.message.as_str()));

        // 宿主再次回传已带 providerCode 的错误对象时，分类、状态码与文案保持幂等不漂移
        let roundtrip_detail = json!({
            "message": err.message,
            "code": err.upstream_code,
            "providerCode": err.code,
            "upstreamCode": err.upstream_code
        });
        let roundtrip_class = classify(403, &roundtrip_detail);
        assert_eq!(roundtrip_class["kind"].as_str(), Some("fatal"));
        assert_eq!(roundtrip_class["status"].as_u64(), Some(403));
        assert_eq!(roundtrip_class["upstream_code"].as_i64(), Some(200_114));
        assert_eq!(roundtrip_class["message"].as_str(), Some(err.message.as_str()));

        // 流内回传（code 为字符串、数字在 upstreamCode）同样不漂移
        let inband_detail = json!({
            "message": err.message,
            "code": CODE_MODEL_SERVICE_DENIED,
            "providerCode": CODE_MODEL_SERVICE_DENIED,
            "upstreamCode": 200114
        });
        let inband_err = upstream(403, &inband_detail, &[]);
        assert_eq!(inband_err.status, Some(403));
        assert_eq!(inband_err.code.as_deref(), Some(CODE_MODEL_SERVICE_DENIED));
        assert_eq!(inband_err.upstream_code, Some(200_114));
        assert_eq!(inband_err.message, err.message);
    }

    #[test]
    fn classifies_empty_and_html_403_as_edge_403_without_leaking_html() {
        let empty_err = edge_403_non_json(true);
        assert_eq!(empty_err.status, Some(403));
        assert_eq!(empty_err.code.as_deref(), Some(CODE_EDGE_403));
        assert_eq!(empty_err.upstream_code, None);
        assert!(empty_err.message.contains("防火墙拦截"));
        assert!(empty_err.message.contains("空响应"));
        assert!(empty_err.message.contains("非登录过期"));

        let html_err = edge_403_non_json(false);
        assert_eq!(html_err.status, Some(403));
        assert_eq!(html_err.code.as_deref(), Some(CODE_EDGE_403));
        assert!(html_err.message.contains("非 JSON 响应"));

        // 宿主将已标记 raccoon_edge_403 的错误回传 classify 时保持幂等
        let detail = json!({
            "message": empty_err.message,
            "code": Value::Null,
            "providerCode": CODE_EDGE_403,
            "upstreamCode": Value::Null
        });
        let c = classify(403, &detail);
        assert_eq!(c["kind"].as_str(), Some("fatal"));
        assert_eq!(c["status"].as_u64(), Some(403));
        assert_eq!(c["message"].as_str(), Some(empty_err.message.as_str()));

        // 裸 HTML 正文或空正文直接进 classify / upstream 也不会透传 HTML 原文
        let long_html = format!(
            "<!DOCTYPE html><html><head><title>403 Forbidden</title><style>body{{color:red}}</style></head><body><h1>403 Forbidden</h1><div>{}</div></body></html>",
            "x".repeat(5000)
        );
        let html_classified = classify(403, &json!(long_html));
        assert_eq!(html_classified["kind"].as_str(), Some("fatal"));
        assert_eq!(html_classified["status"].as_u64(), Some(403));
        let msg = html_classified["message"].as_str().unwrap_or("");
        assert!(msg.contains("防火墙拦截"));
        assert!(!msg.contains("<html"));
        assert!(!msg.contains("<style"));
        assert!(msg.chars().count() < 200);

        let html_upstream = upstream(403, &json!({ "message": long_html }), &[]);
        assert_eq!(html_upstream.code.as_deref(), Some(CODE_EDGE_403));
        assert!(!html_upstream.message.contains("<html"));
        assert!(html_upstream.message.chars().count() < 200);

        let null_upstream = upstream(403, &Value::Null, &[]);
        assert_eq!(null_upstream.code.as_deref(), Some(CODE_EDGE_403));
        assert!(null_upstream.message.contains("空响应"));
    }

    #[test]
    fn classifies_x_tt_system_error_json_403_as_edge_403() {
        let payload = json!({
            "error": {
                "message": "blocked by edge gateway"
            }
        });
        let err = upstream_reply(403, &payload, true, &["my-secret-token"]);
        assert_eq!(err.status, Some(403));
        assert_eq!(err.code.as_deref(), Some(CODE_EDGE_403));
        assert!(err.message.contains("防火墙拦截"));
        assert!(err.message.contains("blocked by edge gateway"));
        assert!(err.message.contains("非登录过期"));

        // 普通非边缘 JSON 403 业务报错仍保持 raccoon_upstream，不被误判为 edge 403
        let biz = upstream_reply(
            403,
            &json!({ "code": "AUTH_ACCOUNT_DISABLED", "message": "账号已停用" }),
            false,
            &[],
        );
        assert_eq!(biz.status, Some(403));
        assert_eq!(biz.code.as_deref(), Some("raccoon_upstream"));
    }

    #[test]
    fn redacts_tokens_refresh_tokens_bearer_and_jwt_in_403_messages() {
        let access = "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.signaturePayloadValue";
        let refresh = "rt_super_secret_refresh_token_1234567890";
        let leaked_payload = json!({
            "error": {
                "code": 200114,
                "message": format!("无权访问模型服务 Authorization: Bearer {access} refresh={refresh}")
            }
        });
        let err = upstream(403, &leaked_payload, &[access, refresh]);
        assert_eq!(err.code.as_deref(), Some(CODE_MODEL_SERVICE_DENIED));
        assert!(!err.message.contains(access));
        assert!(!err.message.contains(refresh));
        assert!(!err.message.contains("eyJhbGci"));
        assert!(err.message.contains("[已隐藏]"));

        // 即使未把 token 传进 secrets，Bearer 和 JWT 形态也会被兜底脱敏
        let unpassed = classify(403, &leaked_payload);
        let msg = unpassed["message"].as_str().unwrap_or("");
        assert!(!msg.contains("eyJhbGci"));
        assert!(!msg.contains("signaturePayloadValue"));
        assert!(msg.contains("[已隐藏]"));
    }
}
