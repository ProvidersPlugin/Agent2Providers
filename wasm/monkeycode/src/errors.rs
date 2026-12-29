//! HTTP 与业务码双校验；404/501 或 SaaS 未部署错误照实返回，不补钱包/套餐。
//! 官方 errcode.go 区分 401 未授权与 403 禁止；后者不是自动续期证据。
//! 不回显网络错误全文、响应体或 URL，避免 Cookie/模型 API Key 泄漏。

use agent2api_wasm_sdk::{json, Error, Value};

use crate::{endpoints::ReadEndpoint, util};

pub fn host_stop(error: &Error) -> bool {
    matches!(
        error.code.as_deref(),
        Some(
            "cancelled"
                | "canceled"
                | "timeout"
                | "deadline_exceeded"
                | "forbidden"
                | "permission_denied"
                | "plugin_unavailable"
                | "plugin_resource_limit"
                | "plugin_trap"
                | "plugin_protocol_error"
                | "plugin_cancelled"
                | "plugin_timeout"
                | "monkeycode_account_changed"
        )
    )
}

pub fn transport(error: Error, endpoint: ReadEndpoint) -> Error {
    // 保留宿主取消、权限和资源边界的码，不转成可重试的业务失败。
    let mut output = Error::http(
        error
            .status
            .filter(|status| (400..600).contains(status))
            .unwrap_or(502),
        format!(
            "MonkeyCode {}未完成（网络或主程序限制），未使用猜测值",
            endpoint.label()
        ),
    );
    output.code = error
        .code
        .or_else(|| Some("monkeycode_transport_error".into()));
    output
}

pub fn protocol(endpoint: ReadEndpoint, detail: &str) -> Error {
    Error::http(
        502,
        format!("MonkeyCode {}响应无效：{detail}", endpoint.label()),
    )
    .with_code("monkeycode_protocol_error")
}

pub fn upstream(status: u16, payload: &Value, endpoint: ReadEndpoint) -> Error {
    let upstream = util::integer(payload, "code");
    let (http, code, message) = if status == 401 || upstream == Some(401) {
        (
            401,
            "monkeycode_session_expired",
            "登录态未通过国内站校验，请重新登录后更新该账号的 monkeycode_ai_session；没有尝试自动登录、续期或其他地区账号".to_string(),
        )
    } else if status == 403 || upstream == Some(403) || matches!(upstream, Some(10001 | 10202)) {
        (
            403,
            "monkeycode_forbidden",
            "当前账号被拒绝访问，请确认账号权限；没有尝试续期或绕过限制".to_string(),
        )
    } else if matches!(status, 404 | 405 | 501) {
        (
            status,
            "monkeycode_endpoint_unavailable",
            format!(
                "{}返回 HTTP {status}，当前服务可能未部署此接口，未使用开源版默认值代替",
                endpoint.label()
            ),
        )
    } else if upstream == Some(10811) {
        (
            409,
            "monkeycode_task_busy",
            "任务名额已占用；未枚举或停止任何其他任务，请在官方页面自行处理".to_string(),
        )
    } else if status == 429 || upstream == Some(429) {
        (
            429,
            "monkeycode_rate_limited",
            "请求过于频繁，请稍后重试；未猜测重置时间".to_string(),
        )
    } else {
        (
            if (400..600).contains(&status) {
                status
            } else {
                502
            },
            "monkeycode_upstream_error",
            format!("{}失败，未生成替代数据", endpoint.label()),
        )
    };
    let detail = extract_detail(payload);
    let suffix = detail
        .as_deref()
        .map(|text| format!("：{text}"))
        .unwrap_or_default();
    let mut error = Error::http(
        http,
        format!(
            "MonkeyCode {message}（上游 HTTP {status}，业务码 {}）{suffix}",
            upstream
                .map(|code| code.to_string())
                .unwrap_or_else(|| "缺失".into())
        ),
    )
    .with_code(code);
    error.upstream_code = upstream;
    error
}

fn extract_detail(body: &Value) -> Option<String> {
    let raw = [
        body.get("message"),
        body.get("msg"),
        body.pointer("/error/message"),
        body.pointer("/error/msg"),
    ]
    .into_iter()
    .flatten()
    .find_map(Value::as_str)?
    .trim();
    if raw.is_empty() || raw.contains("monkeycode_ai_session") {
        return None;
    }
    let clean: String = raw
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .take(512)
        .collect();
    let trimmed = clean.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

fn provider_code(body: &Value) -> Option<&str> {
    ["providerCode", "provider_code", "code"]
        .into_iter()
        .find_map(|key| body.get(key).and_then(Value::as_str))
        .filter(|code| !code.is_empty())
}

pub fn report(error: &Error) -> Value {
    json!({ "status": error.status, "code": error.code,
        "upstreamCode": error.upstream_code, "message": error.message })
}

pub fn replay_forbidden(body: &Value) -> bool {
    ["code", "providerCode", "provider_code"]
        .into_iter()
        .any(|key| {
            body[key].as_str().is_some_and(|code| {
                code.starts_with("monkeycode_task_")
                    || code.starts_with("monkeycode_remote_activity_")
                    || code == "unsupported_parameter"
                    || code == "monkeycode_conversation_bad_input"
            })
        })
}

pub fn classify(status: u16, body: &Value) -> Value {
    let upstream = body["upstreamCode"]
        .as_i64()
        .or_else(|| body["upstream_code"].as_i64())
        .or_else(|| util::integer(body, "code"));
    let pcode = provider_code(body);
    let detail = extract_detail(body);
    let blocked = pcode.is_some_and(|code| code.ends_with("_not_connected"));
    let (kind, http, message) = if blocked {
        (
            "fatal",
            400,
            detail.unwrap_or_else(|| "MonkeyCode 当前输入不能由任务接口表达，请按提示调整".into()),
        )
    } else if upstream == Some(10811)
        || matches!(pcode, Some("monkeycode_task_busy" | "monkeycode_intl_task_busy"))
    {
        (
            "fatal",
            409,
            detail.unwrap_or_else(|| "MonkeyCode 任务名额已占用（10811），请在官网停止或删除残留任务后重试".into()),
        )
    } else if status == 401
        || matches!(upstream, Some(401 | 40100))
        || matches!(pcode, Some("monkeycode_session_expired" | "monkeycode_intl_session_invalid"))
    {
        (
            "token_expired",
            401,
            detail.unwrap_or_else(|| "MonkeyCode 登录态无效或已过期，请重新登录后粘贴 Session".into()),
        )
    } else if status == 429
        || upstream == Some(429)
        || matches!(pcode, Some("monkeycode_rate_limited" | "monkeycode_intl_rate_limited"))
    {
        (
            "quota_limited",
            429,
            detail.unwrap_or_else(|| "MonkeyCode 请求受限，请稍后重试；未确认恢复时间".into()),
        )
    } else {
        let http = if (400..600).contains(&status) {
            status
        } else {
            502
        };
        let message = match detail {
            Some(text) => match upstream {
                Some(code) if !text.contains(&code.to_string()) => {
                    format!("{text}（业务码 {code}）")
                }
                _ => text,
            },
            None => match upstream {
                Some(code) => format!("MonkeyCode 请求未完成（HTTP {http}，业务码 {code}）"),
                None => format!("MonkeyCode 请求未完成（HTTP {http}），未生成替代数据"),
            },
        };
        ("fatal", http, message)
    };
    json!({ "kind": kind, "status": http, "message": message,
        "upstream_code": upstream, "reset_at": null })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classify_preserves_specific_error_details_and_upstream_codes() {
        let missing_image = classify(
            400,
            &json!({
                "message": "账号没有可用的运行环境，请先在官网配置或在账号页填写镜像编号",
                "code": null,
                "providerCode": "monkeycode_image_missing",
                "upstreamCode": null
            }),
        );
        assert_eq!(missing_image["kind"], "fatal");
        assert_eq!(missing_image["status"], 400);
        assert!(missing_image["message"]
            .as_str()
            .is_some_and(|m| m.contains("没有可用的运行环境")));

        let busy = classify(
            409,
            &json!({
                "message": "上游任务名额已占用（10811）：你已有一个正在运行的任务",
                "code": 10811,
                "providerCode": "monkeycode_task_busy",
                "upstreamCode": 10811
            }),
        );
        assert_eq!(busy["status"], 409);
        assert_eq!(busy["upstream_code"], 10811);
        assert!(busy["message"]
            .as_str()
            .is_some_and(|m| m.contains("你已有一个正在运行的任务")));

        let server_err = classify(
            502,
            &json!({
                "message": "MonkeyCode 上游拒绝创建任务：服务器错误",
                "code": 500,
                "providerCode": "monkeycode_task_rejected",
                "upstreamCode": 500
            }),
        );
        assert_eq!(server_err["status"], 502);
        assert!(server_err["message"]
            .as_str()
            .is_some_and(|m| m.contains("服务器错误") && m.contains("500")));
    }
}
