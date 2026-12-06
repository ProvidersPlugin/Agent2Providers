//! Trae正式业务错误：4001/4023仅通道路由不匹配；1005/4008限额；
//! 401/1001/20101失效；4011/9074软拒绝。只检查错误信封，绝不扫描回答正文。
//! 对外固定脱敏文案+数字业务码，不回上游完整响应或携带凭据的URL。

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
    let (status, marker, message) = if marker == "local_precondition" {
        (
            status.clamp(400, 599),
            "local_precondition",
            "Trae 当前操作缺少必要条件",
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
        (400, "trae_route_capability", detail)
    } else if status == 413 || marker == "trae_input_too_large" || input_too_large(&text) {
        (
            413,
            "trae_input_too_large",
            "Trae 请求超出模型上下文或输入长度限制",
        )
    } else if matches!(c, Some(20401 | 20405)) || marker == "trae_device_rejected" {
        (
            403,
            "trae_device_rejected",
            "Trae 设备绑定被拒绝或设备数已达上限，请在官方客户端确认",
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
            "Trae 登录凭据已被拒绝，需要续期或重新登录",
        )
    } else if matches!(c, Some(1005 | 4008)) || marker == "trae_plan_limit" {
        (429, "trae_plan_limit", "Trae 当前模型或套餐额度不足")
    } else if c == Some(9074) {
        (
            429,
            "trae_rate_limited",
            "Trae 当前参与人数过多或临时拒绝本次请求（9074），请稍后重试",
        )
    } else if c == Some(4011) {
        (
            429,
            "trae_rate_limited",
            "Trae 触发上游频率限制（4011），请稍后重试",
        )
    } else if status == 429 {
        (
            429,
            "trae_rate_limited",
            "Trae 接口请求过于频繁（HTTP 429），请稍后重试",
        )
    } else if marker == "trae_rate_limited" {
        (429, "trae_rate_limited", "Trae 触发限流，请稍后重试")
    } else if matches!(c, Some(4001 | 4023)) || marker == "trae_model_unavailable" {
        (
            404,
            "trae_model_unavailable",
            "Trae 当前目录通道不支持这个模型",
        )
    } else if c == Some(10101) {
        (
            400,
            "trae_client_mismatch",
            "Trae 续期凭据与登录应用归属不匹配",
        )
    } else if marker == "trae_content_blocked"
        || matches!(
            body.pointer("/error/code").and_then(Value::as_str),
            Some("content_filter" | "content_policy_violation")
        )
    {
        (403, "trae_content_blocked", "Trae 内容策略拒绝本次请求")
    } else {
        (
            if status >= 400 { status.min(599) } else { 502 },
            "trae_upstream",
            "Trae 上游未接受本次请求",
        )
    };
    let mut error = Error::http(status, message).with_code(marker);
    error.upstream_code = c;
    if marker == "trae_session_expired" {
        error.credential_scope = Some("account".into());
    }
    error
}

pub fn expired() -> Error {
    upstream(401, &json!({ "code": 1001 }))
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
}
