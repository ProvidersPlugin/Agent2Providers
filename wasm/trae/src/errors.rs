//! Trae正式业务错误：4001/4023仅通道路由不匹配；1005/4008限额；
//! 401/1001/20101失效；4011/9074软拒绝。只检查错误信封，绝不扫描回答正文。
//! 对外固定脱敏文案+数字业务码，不回上游完整响应或携带凭据的URL。

use std::borrow::Cow;

use super::util;
use agent2api_wasm_sdk::{json, Error, Value};

pub fn code(value: &Value) -> Option<i64> {
    [
        value.pointer("/error/code"),
        value.pointer("/error/upstream_code"),
        value.get("code"),
        value.get("Code"),
        value.pointer("/ResponseMetadata/Error/Code"),
        value.pointer("/ResponseMetadata/Error/CodeN"),
        value.get("upstreamCode"),
    ]
    .into_iter()
    .flatten()
    .find_map(util::integer)
}

fn raw_message(value: &Value) -> &str {
    [
        value.pointer("/error/message"),
        value.get("message"),
        value.get("msg"),
        value.get("Message"),
        value.pointer("/ResponseMetadata/Error/Message"),
        value.get("__Message.error"),
    ]
    .into_iter()
    .flatten()
    .filter_map(Value::as_str)
    .find(|v| !v.is_empty())
    .unwrap_or("")
}

pub fn message(value: &Value) -> String {
    raw_message(value).to_ascii_lowercase()
}

pub fn failed(value: &Value) -> bool {
    code(value).is_some_and(|c| c != 0)
        || [value.get("code"), value.get("Code")]
            .into_iter()
            .flatten()
            .any(|v| !v.is_null() && util::integer(v).is_none())
        || value
            .get("error")
            .is_some_and(|v| !v.is_null() && *v != false && v.as_str() != Some(""))
        || value
            .pointer("/ResponseMetadata/Error")
            .is_some_and(|v| !v.is_null())
        || value["success"] == false
}

fn input_too_large(text: &str) -> bool {
    [
        "too long",
        "too many tokens",
        "context length",
        "maximum context",
        "context window",
        "request entity too large",
        "input too large",
        "输入过长",
        "内容过长",
        "上下文过长",
        "上下文长度",
        "超出模型上限",
    ]
    .iter()
    .any(|marker| text.contains(marker))
}

fn is_safe_code_token(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.is_empty()
        || bytes.len() > 40
        || value == "0"
        || value.starts_with("trae_")
        || value == "local_precondition"
    {
        return false;
    }
    if !bytes.iter().any(u8::is_ascii_alphabetic) {
        return false;
    }
    if !bytes
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || matches!(*b, b'_' | b'-'))
    {
        return false;
    }
    if bytes.len() >= 24 && bytes.iter().all(|b| b.is_ascii_hexdigit() || *b == b'-') {
        return false;
    }
    true
}

fn text_code(body: &Value) -> Option<&str> {
    [
        body.pointer("/ResponseMetadata/Error/Code"),
        body.pointer("/error/code"),
        body.get("code"),
        body.get("Code"),
    ]
    .into_iter()
    .flatten()
    .filter_map(Value::as_str)
    .map(str::trim)
    .find(|value| is_safe_code_token(value))
}

const IMAGE_UPLOAD_FIXED_MESSAGES: [&str; 13] = [
    "Trae 图片上传失败",
    "Trae 图片上传地址申请失败",
    "Trae 图片直传失败",
    "Trae 图片上传接口未获插件授权",
    "Trae 图片上传目标域名未获插件授权",
    "Trae 图片上传目标域名解析到受限内网地址，已拦截直连",
    "Trae 图片上传地址无效",
    "Trae 图片上传地址不安全",
    "Trae 图片上传节点缺失",
    "Trae 图片上传仅支持 HTTPS 节点",
    "Trae 图片上传节点格式无效",
    "Trae 图片存储路径无效",
    "Trae 图片上传申请缺少存储信息",
];

pub(crate) fn is_safe_host_token(host: &str) -> bool {
    let bytes = host.as_bytes();
    if bytes.is_empty() || bytes.len() > 253 || !host.contains('.') || host.contains("..") {
        return false;
    }
    if matches!(bytes[0], b'.' | b'-') || matches!(bytes[bytes.len() - 1], b'.' | b'-') {
        return false;
    }
    if !bytes
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(*b, b'.' | b'-'))
    {
        return false;
    }
    host.split('.')
        .all(|label| !label.is_empty() && !label.starts_with('-') && !label.ends_with('-'))
}

fn is_safe_host_list(inner: &str) -> bool {
    let mut count = 0usize;
    for token in inner.split('、') {
        count += 1;
        if count > 3 || !is_safe_host_token(token) {
            return false;
        }
    }
    count > 0
}

fn is_valid_http_status_str(http: &str) -> bool {
    http.len() == 3
        && http.bytes().all(|b| b.is_ascii_digit())
        && matches!(http.parse::<u16>(), Ok(100..=599))
}

fn is_nonzero_canonical_i64(biz: &str) -> bool {
    biz.parse::<i64>()
        .ok()
        .is_some_and(|n| n != 0 && n.to_string() == biz)
}

fn is_preserved_http_biz_detail(inner: &str, allow_text_code: bool) -> bool {
    let mut saw_http = false;
    let mut saw_biz = false;
    let mut count = 0usize;
    for part in inner.split('，') {
        count += 1;
        if count > 2 {
            return false;
        }
        if let Some(http) = part.strip_prefix("HTTP ") {
            if saw_http || saw_biz || !is_valid_http_status_str(http) {
                return false;
            }
            saw_http = true;
        } else if let Some(biz) = part.strip_prefix("业务码 ") {
            if saw_biz {
                return false;
            }
            if !is_nonzero_canonical_i64(biz) && (!allow_text_code || !is_safe_code_token(biz)) {
                return false;
            }
            saw_biz = true;
        } else {
            return false;
        }
    }
    saw_http || saw_biz
}

fn is_preserved_fallback(message: &str) -> bool {
    if message == "Trae 上游未接受本次请求" {
        return true;
    }
    let Some(inner) = message
        .strip_prefix("Trae 上游未接受本次请求（")
        .and_then(|rest| rest.strip_suffix('）'))
    else {
        return false;
    };
    is_preserved_http_biz_detail(inner, true)
}

fn is_preserved_image_upload_failed(message: &str) -> bool {
    if IMAGE_UPLOAD_FIXED_MESSAGES.contains(&message) {
        return true;
    }
    if let Some(inner) = message
        .strip_prefix("Trae 图片上传目标域名（")
        .and_then(|rest| rest.strip_suffix("）未获插件授权"))
    {
        return is_safe_host_list(inner);
    }
    if let Some(inner) = message
        .strip_prefix("Trae 图片上传目标域名（")
        .and_then(|rest| rest.strip_suffix("）解析到受限内网地址，已拦截直连"))
    {
        return is_safe_host_list(inner);
    }
    if let Some(inner) = message
        .strip_prefix("Trae 图片上传地址申请失败（")
        .and_then(|rest| rest.strip_suffix('）'))
    {
        return is_preserved_http_biz_detail(inner, false);
    }
    if let Some(http) = message
        .strip_prefix("Trae 图片直传失败（HTTP ")
        .and_then(|rest| rest.strip_suffix('）'))
    {
        return is_valid_http_status_str(http);
    }
    false
}

/// 构造脱敏的图片上传错误；非白名单文案统一收敛为固定安全提示，绝不回显凭据或签名 URL。
pub fn image_upload_failed(status: u16, message: impl Into<String>, upstream_code: Option<i64>) -> Error {
    let resolved_status = if (400..=599).contains(&status) { status } else { 502 };
    let candidate = message.into();
    let safe_message = if is_preserved_image_upload_failed(&candidate) {
        candidate
    } else {
        "Trae 图片上传失败".to_string()
    };
    let mut error = Error::http(resolved_status, safe_message).with_code("trae_image_upload_failed");
    error.upstream_code = upstream_code.filter(|c| *c != 0);
    error
}

/// 将 `get_resource_upload_url` 的上游非 2xx/业务失败响应转为脱敏的 `trae_image_upload_failed`。
pub fn upload_apply_failed(status: u16, body: &Value) -> Error {
    let biz = code(body).filter(|c| *c != 0);
    let mut parts: Vec<String> = Vec::with_capacity(2);
    if (100..=599).contains(&status) {
        parts.push(format!("HTTP {status}"));
    }
    if let Some(c) = biz {
        parts.push(format!("业务码 {c}"));
    }
    let detail = if parts.is_empty() {
        "Trae 图片上传地址申请失败".to_string()
    } else {
        format!("Trae 图片上传地址申请失败（{}）", parts.join("，"))
    };
    image_upload_failed(status, detail, biz)
}

fn is_safe_reject_tag(tag: &str) -> bool {
    let bytes = tag.as_bytes();
    if bytes.len() < 5 || bytes.len() > 8 || bytes[0] != b'[' || bytes[bytes.len() - 1] != b']' {
        return false;
    }
    let inner = &bytes[1..bytes.len() - 1];
    let alpha_len = inner.iter().take_while(|b| b.is_ascii_uppercase()).count();
    if !(1..=2).contains(&alpha_len) {
        return false;
    }
    let rest = &inner[alpha_len..];
    (2..=4).contains(&rest.len()) && rest.iter().all(u8::is_ascii_digit)
}

fn extract_reject_tag(raw: &str) -> Option<&str> {
    let bytes = raw.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'[' {
            if let Some(rel_end) = bytes[i + 1..].iter().position(|b| *b == b']') {
                let end = i + 1 + rel_end + 1;
                if let Some(candidate) = raw.get(i..end) {
                    if is_safe_reject_tag(candidate) {
                        return Some(candidate);
                    }
                }
                i = end;
                continue;
            }
            break;
        }
        i += 1;
    }
    None
}

fn is_preserved_access_rejected(message: &str) -> bool {
    let Some(inner) = message
        .strip_prefix("Trae 上游拒绝访问（")
        .and_then(|rest| rest.strip_suffix("），可能是网关校验未通过或账号受限"))
    else {
        return false;
    };
    let rest = inner
        .strip_prefix("v5，")
        .or_else(|| inner.strip_prefix("v3，"))
        .or_else(|| inner.strip_prefix("legacy，"))
        .unwrap_or(inner);
    let Some(after_code) = rest.strip_prefix("HTTP 403，业务码 4011") else {
        return false;
    };
    if after_code.is_empty() {
        return true;
    }
    after_code
        .strip_prefix(' ')
        .is_some_and(is_safe_reject_tag)
}

fn format_access_rejected(channel: Option<&str>, tag: Option<&str>) -> String {
    let mut detail = String::with_capacity(48);
    if let Some(ch) = channel.filter(|ch| matches!(*ch, "v5" | "v3" | "legacy")) {
        detail.push_str(ch);
        detail.push('，');
    }
    detail.push_str("HTTP 403，业务码 4011");
    if let Some(t) = tag.filter(|t| is_safe_reject_tag(t)) {
        detail.push(' ');
        detail.push_str(t);
    }
    format!("Trae 上游拒绝访问（{detail}），可能是网关校验未通过或账号受限")
}

fn fallback_message(status: u16, upstream_code: Option<i64>, body: &Value) -> String {
    let mut parts: Vec<String> = Vec::with_capacity(2);
    if (100..=599).contains(&status) {
        parts.push(format!("HTTP {status}"));
    }
    if let Some(biz) = upstream_code.filter(|code| *code != 0) {
        parts.push(format!("业务码 {biz}"));
    } else if let Some(biz) = text_code(body) {
        parts.push(format!("业务码 {biz}"));
    }
    if parts.is_empty() {
        "Trae 上游未接受本次请求".to_string()
    } else {
        format!("Trae 上游未接受本次请求（{}）", parts.join("，"))
    }
}

pub fn upstream(status: u16, body: &Value) -> Error {
    let c = code(body);
    let text = message(body);
    let meta_code = body
        .pointer("/ResponseMetadata/Error/Code")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    let marker = [
        body.get("providerCode"),
        body.pointer("/error/code"),
        body.get("code"),
    ]
    .into_iter()
    .flatten()
    .filter_map(Value::as_str)
    .find(|v| v.starts_with("trae_") || *v == "local_precondition")
    .unwrap_or("");
    let (status, marker, message): (u16, &'static str, Cow<'static, str>) = if marker
        == "local_precondition"
    {
        (
            status.clamp(400, 599),
            "local_precondition",
            Cow::Borrowed("Trae 当前操作缺少必要条件"),
        )
    } else if marker == "trae_route_capability" {
        let detail = match raw_message(body) {
            "Trae 当前账号目录明确此模型不支持图片，请选择支持图片的模型" => {
                "Trae 当前账号目录明确此模型不支持图片，请选择支持图片的模型"
            }
            "Trae 当前账号目录未声明所选思考档位" => {
                "Trae 当前账号目录未声明所选思考档位"
            }
            _ => "Trae 当前账号目录不支持本次请求所需的模型能力",
        };
        (400, "trae_route_capability", Cow::Borrowed(detail))
    } else if marker == "trae_image_upload_failed" {
        // 必须在 403/4011、401、413、429 等分支之前处理，避免二次 classify 误判成 trae_access_rejected。
        let resolved_status = if (400..=599).contains(&status) { status } else { 502 };
        let raw = raw_message(body);
        let detail = if is_preserved_image_upload_failed(raw) {
            Cow::Owned(raw.to_string())
        } else {
            Cow::Borrowed("Trae 图片上传失败")
        };
        (resolved_status, "trae_image_upload_failed", detail)
    } else if marker == "trae_compaction_required" {
        // 必须在 status == 413 通用分支之前处理，避免二次 classify 被改写为 trae_input_too_large。
        (
            413,
            "trae_compaction_required",
            Cow::Borrowed(
                "Trae v5 上下文触发上游压缩上限（compaction_required），可压缩上下文或改用 -max 模型",
            ),
        )
    } else if c == Some(4026) {
        (
            413,
            "trae_input_too_large",
            Cow::Borrowed("Trae 单轮输入超出当前模型档位上限（4026，可压缩上下文或改用 -max 模型）"),
        )
    } else if status == 413
        || c == Some(4000104)
        || marker == "trae_input_too_large"
        || input_too_large(&text)
    {
        (
            413,
            "trae_input_too_large",
            Cow::Borrowed("Trae 请求超出模型上下文或输入长度限制"),
        )
    } else if marker == "trae_v5_stall" {
        (
            400,
            "trae_v5_stall",
            Cow::Borrowed("Trae 新通道长时间未返回进展，当前模型可能暂不可用"),
        )
    } else if matches!(c, Some(20401 | 20405)) || marker == "trae_device_rejected" {
        (
            403,
            "trae_device_rejected",
            Cow::Borrowed("Trae 设备绑定被拒绝或设备数已达上限，请在官方客户端确认"),
        )
    } else if status == 401
        || matches!(c, Some(1001 | 401 | 20101))
        || marker == "trae_session_expired"
        || matches!(
            meta_code.as_str(),
            "unauthorized" | "invalidtoken" | "tokenexpired"
        )
        || text.contains("not able to authenticate")
        || text.contains("unable to authenticate")
        || text.contains("refresh token is invalid")
    {
        (
            401,
            "trae_session_expired",
            Cow::Borrowed("Trae 登录凭据已被拒绝，需要续期或重新登录"),
        )
    } else if matches!(c, Some(1005 | 4008)) || marker == "trae_plan_limit" {
        (
            429,
            "trae_plan_limit",
            Cow::Borrowed("Trae 当前模型或套餐额度不足"),
        )
    } else if c == Some(9074) {
        (
            429,
            "trae_rate_limited",
            Cow::Borrowed("Trae 当前参与人数过多或临时拒绝本次请求（9074），请稍后重试"),
        )
    } else if marker == "trae_access_rejected"
        || (c == Some(4011) && (status == 403 || text.contains("access_rejected")))
    {
        let raw = raw_message(body);
        let detail = if marker == "trae_access_rejected" && is_preserved_access_rejected(raw) {
            Cow::Owned(raw.to_string())
        } else {
            Cow::Owned(format_access_rejected(None, extract_reject_tag(raw)))
        };
        (403, "trae_access_rejected", detail)
    } else if c == Some(4011) {
        (
            429,
            "trae_rate_limited",
            Cow::Borrowed("Trae 触发上游频率限制（4011），请稍后重试"),
        )
    } else if status == 429 {
        (
            429,
            "trae_rate_limited",
            Cow::Borrowed("Trae 接口请求过于频繁（HTTP 429），请稍后重试"),
        )
    } else if marker == "trae_rate_limited" {
        (
            429,
            "trae_rate_limited",
            Cow::Borrowed("Trae 触发限流，请稍后重试"),
        )
    } else if matches!(c, Some(4001 | 4023)) || marker == "trae_model_unavailable" {
        (
            404,
            "trae_model_unavailable",
            Cow::Borrowed("Trae 当前目录通道不支持这个模型"),
        )
    } else if c == Some(10101) {
        (
            400,
            "trae_client_mismatch",
            Cow::Borrowed("Trae 续期凭据与登录应用归属不匹配"),
        )
    } else if marker == "trae_content_blocked"
        || matches!(
            body.pointer("/error/code").and_then(Value::as_str),
            Some("content_filter" | "content_policy_violation")
        )
    {
        (
            403,
            "trae_content_blocked",
            Cow::Borrowed("Trae 内容策略拒绝本次请求"),
        )
    } else {
        let resolved_status = if status >= 400 { status.min(599) } else { 502 };
        let detail = if marker == "trae_upstream" && is_preserved_fallback(raw_message(body)) {
            raw_message(body).to_string()
        } else {
            fallback_message(status, c, body)
        };
        (resolved_status, "trae_upstream", Cow::Owned(detail))
    };
    let mut error = Error::http(status, message).with_code(marker);
    error.upstream_code = c;
    if marker == "trae_session_expired" {
        error.credential_scope = Some("account".into());
    }
    error
}

/// 在保留脱敏边界的前提下，为拒绝访问错误附带白名单通道标签（`v5` / `v3` / `legacy`）。
#[allow(dead_code)]
pub fn upstream_on(channel: &'static str, status: u16, body: &Value) -> Error {
    let mut error = upstream(status, body);
    if error.code.as_deref() == Some("trae_access_rejected")
        && matches!(channel, "v5" | "v3" | "legacy")
    {
        let tag = extract_reject_tag(&error.message).map(str::to_string);
        error.message = format_access_rejected(Some(channel), tag.as_deref());
    }
    error
}

pub fn expired() -> Error {
    upstream(401, &json!({ "code": 1001 }))
}

#[allow(dead_code)]
pub(crate) fn compaction_required() -> Error {
    Error::http(
        413,
        "Trae v5 上下文触发上游压缩上限（compaction_required），可压缩上下文或改用 -max 模型",
    )
    .with_code("trae_compaction_required")
}

pub fn classify(status: u16, value: &Value) -> Value {
    let error = upstream(status, value);
    let kind = match error.code.as_deref() {
        Some("trae_session_expired") => "token_expired",
        Some("trae_plan_limit" | "trae_rate_limited") => "quota_limited",
        Some("trae_content_blocked") => "content_blocked",
        _ => "fatal",
    };
    json!({ "kind": kind, "status": error.status, "message": error.message, "upstream_code": error.upstream_code, "reset_at": null })
}

pub fn transport(error: Error) -> Error {
    match error.code.as_deref() {
        Some("timeout") => Error::http(504, "Trae 请求超时").with_code("timeout"),
        Some("aborted") => Error::http(499, "Trae 请求已取消").with_code("aborted"),
        Some("forbidden") => {
            Error::http(403, "Trae 请求未获主程序授权").with_code("local_precondition")
        }
        _ => Error::http(502, "Trae 网络请求失败，请检查出口网络").with_code("trae_transport"),
    }
}

pub fn stream(error: &Error) -> Value {
    json!({ "error": { "message": error.message, "code": error.code, "upstream_code": error.upstream_code,
        "status": error.status.unwrap_or(502), "type": "upstream_error" } })
}

pub fn route_retry(error: &Error, original_status: u16) -> bool {
    !matches!(original_status, 401 | 403 | 429)
        && matches!(error.upstream_code, Some(4001 | 4023 | 1005))
        && error.code.as_deref() != Some("trae_input_too_large")
}

pub fn terminal_code(error: &Error) -> bool {
    error.status == Some(401)
        || error.status == Some(403)
        || error.status == Some(429)
        || error
            .code
            .as_deref()
            .is_some_and(|code| matches!(code, "local_precondition" | "aborted" | "timeout"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn route_capability_preserves_local_messages_and_code() {
        let img = classify(
            400,
            &json!({
                "providerCode": "trae_route_capability",
                "message": "Trae 当前账号目录明确此模型不支持图片，请选择支持图片的模型"
            }),
        );
        assert_eq!(img["kind"], json!("fatal"));
        assert_eq!(img["status"], json!(400));
        assert_eq!(
            img["message"],
            json!("Trae 当前账号目录明确此模型不支持图片，请选择支持图片的模型")
        );

        let fallback = upstream(
            400,
            &json!({ "providerCode": "trae_route_capability", "message": "raw secret text" }),
        );
        assert_eq!(fallback.code.as_deref(), Some("trae_route_capability"));
        assert_eq!(
            fallback.message,
            "Trae 当前账号目录不支持本次请求所需的模型能力"
        );
    }

    #[test]
    fn distinguishes_9074_4011_and_http_429_messages_and_classification() {
        let e9074 = upstream(200, &json!({ "code": 9074, "message": "busy" }));
        assert_eq!(e9074.status, Some(429));
        assert_eq!(e9074.code.as_deref(), Some("trae_rate_limited"));
        assert_eq!(e9074.upstream_code, Some(9074));
        assert!(e9074.message.contains("9074"));

        let e4011 = upstream(200, &json!({ "code": 4011 }));
        assert_eq!(e4011.status, Some(429));
        assert_eq!(e4011.code.as_deref(), Some("trae_rate_limited"));
        assert_eq!(e4011.upstream_code, Some(4011));
        assert!(e4011.message.contains("4011"));

        let e429 = upstream(429, &Value::Null);
        assert_eq!(e429.status, Some(429));
        assert_eq!(e429.code.as_deref(), Some("trae_rate_limited"));
        assert_eq!(e429.upstream_code, None);
        assert!(e429.message.contains("429"));

        // 三类提示文案互不相同，且都不含「已签到/已领取」。
        assert_ne!(e9074.message, e4011.message);
        assert_ne!(e9074.message, e429.message);
        assert_ne!(e4011.message, e429.message);
        for msg in [&e9074.message, &e4011.message, &e429.message] {
            assert!(!msg.contains("已签到") && !msg.contains("已领取"));
        }

        // HTTP 429 同时携带业务码 9074/4011 时优先展示明确业务码文案。
        assert_eq!(
            upstream(429, &json!({ "code": 9074 })).message,
            e9074.message
        );
        assert_eq!(
            upstream(429, &json!({ "code": 4011 })).message,
            e4011.message
        );

        // classify 均维持 quota_limited 且保留 upstream_code。
        let c9074 = classify(200, &json!({ "code": 9074 }));
        assert_eq!(c9074["kind"], json!("quota_limited"));
        assert_eq!(c9074["upstream_code"], json!(9074));
        assert_eq!(c9074["message"], json!(e9074.message));

        let c4011 = classify(200, &json!({ "code": 4011 }));
        assert_eq!(c4011["kind"], json!("quota_limited"));
        assert_eq!(c4011["upstream_code"], json!(4011));
        assert_eq!(c4011["message"], json!(e4011.message));

        let c429 = classify(429, &json!({}));
        assert_eq!(c429["kind"], json!("quota_limited"));
        assert_eq!(c429["upstream_code"], Value::Null);
        assert_eq!(c429["message"], json!(e429.message));
    }

    #[test]
    fn fallback_includes_sanitized_http_status_and_business_code() {
        let http_502 = upstream(502, &Value::Null);
        assert_eq!(http_502.status, Some(502));
        assert_eq!(http_502.code.as_deref(), Some("trae_upstream"));
        assert_eq!(http_502.message, "Trae 上游未接受本次请求（HTTP 502）");

        let http_503 = upstream(503, &json!({ "message": "secret bearer tok" }));
        assert_eq!(http_503.status, Some(503));
        assert_eq!(http_503.message, "Trae 上游未接受本次请求（HTTP 503）");

        let sse_code = upstream(
            200,
            &json!({ "code": 4028, "message": "Bearer sk-secret-should-not-leak" }),
        );
        assert_eq!(sse_code.status, Some(502));
        assert_eq!(sse_code.upstream_code, Some(4028));
        assert_eq!(
            sse_code.message,
            "Trae 上游未接受本次请求（HTTP 200，业务码 4028）"
        );

        // 宿主二次 classify 传入已折算的 502 与原脱敏文案时，保留真实 HTTP 200 而不覆盖成 HTTP 502。
        let reclassified = classify(
            502,
            &json!({
                "providerCode": "trae_upstream",
                "code": 4028,
                "upstreamCode": 4028,
                "message": sse_code.message
            }),
        );
        assert_eq!(reclassified["kind"], json!("fatal"));
        assert_eq!(reclassified["status"], json!(502));
        assert_eq!(reclassified["upstream_code"], json!(4028));
        assert_eq!(
            reclassified["message"],
            json!("Trae 上游未接受本次请求（HTTP 200，业务码 4028）")
        );

        // 伪造 trae_upstream 携带任意原始文案时绝不回显。
        let spoofed = upstream(
            502,
            &json!({
                "providerCode": "trae_upstream",
                "message": "Bearer secret-token-123"
            }),
        );
        assert_eq!(spoofed.message, "Trae 上游未接受本次请求（HTTP 502）");

        // code=0 不作为业务码展示；OpenAPI 安全短码可展示，凭据/长串被过滤。
        let zero_code = upstream(200, &json!({ "code": 0, "success": false }));
        assert_eq!(zero_code.message, "Trae 上游未接受本次请求（HTTP 200）");

        let meta_code = upstream(
            500,
            &json!({ "ResponseMetadata": { "Error": { "Code": "ServiceUnavailable" } } }),
        );
        assert_eq!(
            meta_code.message,
            "Trae 上游未接受本次请求（HTTP 500，业务码 ServiceUnavailable）"
        );

        let unsafe_code = upstream(
            500,
            &json!({ "code": "eyJhbGciOiJIUzI1NiJ9.payload.sig" }),
        );
        assert_eq!(unsafe_code.message, "Trae 上游未接受本次请求（HTTP 500）");
    }

    #[test]
    fn distinguishes_http_403_access_rejected_4011_from_rate_limit_4011() {
        let rejected = upstream(
            403,
            &json!({ "code": 4011, "message": "access_rejected [U002] Bearer secret-token" }),
        );
        assert_eq!(rejected.status, Some(403));
        assert_eq!(rejected.code.as_deref(), Some("trae_access_rejected"));
        assert_eq!(rejected.upstream_code, Some(4011));
        assert_eq!(
            rejected.message,
            "Trae 上游拒绝访问（HTTP 403，业务码 4011 [U002]），可能是网关校验未通过或账号受限"
        );
        assert!(!rejected.message.contains("secret-token"));

        // 带白名单通道标签（v5 / v3 / legacy），且非法标签/长文本绝不回显。
        let rejected_v5 = upstream_on(
            "v5",
            403,
            &json!({ "code": 4011, "message": "access_rejected [U002] Bearer secret-token" }),
        );
        assert_eq!(
            rejected_v5.message,
            "Trae 上游拒绝访问（v5，HTTP 403，业务码 4011 [U002]），可能是网关校验未通过或账号受限"
        );
        let rejected_unsafe_tag = upstream_on(
            "v5",
            403,
            &json!({ "code": 4011, "message": "access_rejected [BEARER_SECRET]" }),
        );
        assert_eq!(
            rejected_unsafe_tag.message,
            "Trae 上游拒绝访问（v5，HTTP 403，业务码 4011），可能是网关校验未通过或账号受限"
        );

        let rate = upstream(200, &json!({ "code": 4011, "message": "rate limit" }));
        assert_eq!(rate.status, Some(429));
        assert_eq!(rate.code.as_deref(), Some("trae_rate_limited"));
        assert_eq!(rate.upstream_code, Some(4011));
        assert_ne!(rejected.message, rate.message);

        // HTTP 200 SSE 中明确带有 access_rejected 时同样区分，不误判成普通限流。
        let sse_rejected = upstream(
            200,
            &json!({ "code": 4011, "message": "access_rejected [U002]" }),
        );
        assert_eq!(sse_rejected.status, Some(403));
        assert_eq!(sse_rejected.code.as_deref(), Some("trae_access_rejected"));
        assert_eq!(sse_rejected.upstream_code, Some(4011));

        // 宿主 classify 与二次 classify 保持幂等且保留通道名、子码与 upstream_code。
        let classified = classify(
            403,
            &json!({ "code": 4011, "message": "access_rejected [U002]" }),
        );
        assert_eq!(classified["kind"], json!("fatal"));
        assert_eq!(classified["status"], json!(403));
        assert_eq!(classified["upstream_code"], json!(4011));
        assert_eq!(classified["message"], json!(rejected.message));

        let reclassified_v5 = classify(
            403,
            &json!({
                "providerCode": "trae_access_rejected",
                "upstreamCode": 4011,
                "message": rejected_v5.message
            }),
        );
        assert_eq!(reclassified_v5["message"], json!(rejected_v5.message));

        let spoofed = classify(
            403,
            &json!({
                "providerCode": "trae_access_rejected",
                "upstreamCode": 4011,
                "message": "Trae 上游拒绝访问（evil，HTTP 403，业务码 4011 [SECRET]），可能是网关校验未通过或账号受限"
            }),
        );
        assert_eq!(
            spoofed["message"],
            json!("Trae 上游拒绝访问（HTTP 403，业务码 4011），可能是网关校验未通过或账号受限")
        );
    }

    #[test]
    fn image_upload_failed_sanitizes_and_never_reclassifies_as_access_rejected() {
        let apply_403 = upload_apply_failed(
            403,
            &json!({ "code": 4011, "message": "access_rejected Bearer secret https://signed.example/?sig=1" }),
        );
        assert_eq!(apply_403.status, Some(403));
        assert_eq!(apply_403.code.as_deref(), Some("trae_image_upload_failed"));
        assert_eq!(apply_403.upstream_code, Some(4011));
        assert_eq!(apply_403.message, "Trae 图片上传地址申请失败（HTTP 403，业务码 4011）");
        assert!(!apply_403.message.contains("Bearer") && !apply_403.message.contains("https://"));

        // 二次 classify 绝不能被 403 + 4011 分支劫持成 trae_access_rejected。
        let reclassified = classify(
            403,
            &json!({
                "providerCode": "trae_image_upload_failed",
                "upstreamCode": 4011,
                "message": apply_403.message
            }),
        );
        assert_eq!(reclassified["kind"], json!("fatal"));
        assert_eq!(reclassified["status"], json!(403));
        assert_eq!(reclassified["upstream_code"], json!(4011));
        assert_eq!(reclassified["message"], json!(apply_403.message));

        // 200 + 业务码折算为 502 但保留原始 HTTP 200 说明；code=0 不展示。
        let apply_200 = upload_apply_failed(200, &json!({ "code": 4011 }));
        assert_eq!(apply_200.status, Some(502));
        assert_eq!(apply_200.message, "Trae 图片上传地址申请失败（HTTP 200，业务码 4011）");
        let apply_zero = upload_apply_failed(500, &json!({ "code": 0, "message": "secret" }));
        assert_eq!(apply_zero.status, Some(500));
        assert_eq!(apply_zero.upstream_code, None);
        assert_eq!(apply_zero.message, "Trae 图片上传地址申请失败（HTTP 500）");

        // 阶段 2 与未授权白名单文案可保留；非法或含敏感内容的伪造文案一律收敛。
        let put_503 = image_upload_failed(502, "Trae 图片直传失败（HTTP 503）", None);
        assert_eq!(
            upstream(502, &json!({ "providerCode": "trae_image_upload_failed", "message": put_503.message })).message,
            "Trae 图片直传失败（HTTP 503）"
        );
        for msg in [
            "Trae 图片上传接口未获插件授权",
            "Trae 图片上传目标域名未获插件授权",
            "Trae 图片上传目标域名解析到受限内网地址，已拦截直连",
            "Trae 图片上传目标域名（tos-cn-beijing.ivolces.com）未获插件授权",
            "Trae 图片上传目标域名（a.volces.com、b.bytetos.com、c.byteimg.com）未获插件授权",
            "Trae 图片上传目标域名（x.ivolces.com）解析到受限内网地址，已拦截直连",
        ] {
            let built = image_upload_failed(502, msg, None);
            assert_eq!(built.status, Some(502));
            assert_eq!(built.message, msg);
            let again = classify(
                502,
                &json!({ "providerCode": "trae_image_upload_failed", "message": built.message }),
            );
            assert_eq!(again["status"], json!(502));
            assert_eq!(again["message"], json!(msg));
        }
        for bad in [
            "Bearer secret-token https://tos.example/a?X-Amz-Signature=123",
            "Trae 图片上传地址申请失败（HTTP 403，业务码 Bearer）",
            "Trae 图片直传失败（HTTP 999）",
            "Trae 图片上传目标域名（a.volces.com/path?sig=1）未获插件授权",
            "Trae 图片上传目标域名（A.VOLCES.COM）未获插件授权",
            "Trae 图片上传目标域名（a.com、b.com、c.com、d.com）未获插件授权",
            "Trae 图片上传目标域名（..evil.com）解析到受限内网地址，已拦截直连",
        ] {
            let sanitized = upstream(
                502,
                &json!({ "providerCode": "trae_image_upload_failed", "message": bad }),
            );
            assert_eq!(sanitized.code.as_deref(), Some("trae_image_upload_failed"));
            assert_eq!(sanitized.message, "Trae 图片上传失败");
        }
    }

    #[test]
    fn compaction_required_preserves_413_code_without_colliding_input_too_large() {
        let err = compaction_required();
        assert_eq!(err.status, Some(413));
        assert_eq!(err.code.as_deref(), Some("trae_compaction_required"));
        assert!(err.message.contains("compaction_required"));

        // 即使伴随 413 状态码与 too long 文本，二次 classify 仍保留 trae_compaction_required。
        let up = upstream(
            413,
            &json!({ "providerCode": "trae_compaction_required", "message": "input too long" }),
        );
        assert_eq!(up.status, Some(413));
        assert_eq!(up.code.as_deref(), Some("trae_compaction_required"));
        assert_eq!(up.message, err.message);

        let classified = classify(
            413,
            &json!({ "code": "trae_compaction_required", "message": "context length exceeded" }),
        );
        assert_eq!(classified["kind"], json!("fatal"));
        assert_eq!(classified["status"], json!(413));
        assert_eq!(classified["message"], json!(err.message));
    }
}
