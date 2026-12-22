//! 只判上游错误对象，不扫描模型回答。四档分类/10秒瞬时退避沿用原生 adapter.rs。
//! 对外不透传原始 Google 响应或 URL，避免错误正文回显授权码、令牌或 state。

use super::util;
use agent2api_wasm_sdk::{json, Error, Value};

pub fn inner(value: &Value) -> &Value {
    value
        .get("response")
        .filter(|v| v.is_object())
        .unwrap_or(value)
}
fn object(value: &Value) -> &Value {
    if let Some(error) = value.get("error").filter(|v| v.is_object()) {
        return error;
    }
    let value = inner(value);
    value
        .get("error")
        .filter(|v| v.is_object())
        .unwrap_or(value)
}
fn marker(value: &Value) -> String {
    [
        value.get("providerCode"),
        value.get("code"),
        object(value).get("code"),
    ]
    .into_iter()
    .flatten()
    .filter_map(Value::as_str)
    .find(|v| {
        v.starts_with("antigravity_")
            || matches!(
                *v,
                "usage_verification_required"
                    | "usage_unavailable"
                    | "invalid_prompt"
                    | "account_model_unavailable"
                    | "account_model_permissions_unknown"
                    | "model_not_available_for_account"
                    | "credential_conflict"
                    | "local_precondition"
                    | "plugin_resource_limit"
                    | "aborted"
                    | "image_output_uncertain"
            )
    })
    .unwrap_or("")
    .to_string()
}
fn text(value: &Value) -> String {
    let error = object(value);
    format!(
        "{} {}",
        util::text(error, &["status"]),
        util::text(error, &["message"])
    )
    .to_ascii_lowercase()
}
pub fn failed(value: &Value) -> bool {
    [value.get("error"), inner(value).get("error")]
        .into_iter()
        .flatten()
        .any(|v| !v.is_null() && *v != false && v.as_str() != Some(""))
}
pub fn numeric_code(value: &Value) -> Option<i64> {
    [
        object(value).get("code"),
        value.get("upstream_code"),
        value.get("upstreamCode"),
    ]
    .into_iter()
    .flatten()
    .find_map(util::integer)
}

pub fn content_blocked(value: &Value) -> bool {
    let inner = inner(value);
    if inner
        .pointer("/promptFeedback/blockReason")
        .and_then(Value::as_str)
        .is_some_and(|v| !v.is_empty() && v != "BLOCK_REASON_UNSPECIFIED")
    {
        return true;
    }
    if inner
        .get("candidates")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .any(|c| {
            matches!(
                c["finishReason"].as_str(),
                Some(
                    "SAFETY"
                        | "RECITATION"
                        | "BLOCKLIST"
                        | "PROHIBITED_CONTENT"
                        | "SPII"
                        | "IMAGE_SAFETY"
                )
            )
        })
    {
        return true;
    }
    let message = text(value);
    [
        "content_filter",
        "content_policy",
        "safety policy",
        "blocked by safety",
        "prohibited_content",
        "blocked by content",
        "blocked by security policy",
        "unapproved channel",
        "illegal api invocation",
    ]
    .iter()
    .any(|term| message.contains(term))
}

fn duration(value: &Value) -> Option<u64> {
    let seconds = if let Some(text) = value.as_str() {
        let mut number = String::new();
        let mut total = 0.0f64;
        let mut seen = false;
        for byte in text.trim().bytes() {
            if byte.is_ascii_digit() || byte == b'.' {
                number.push(char::from(byte));
                continue;
            }
            let scale = match byte {
                b'h' => 3600.0,
                b'm' => 60.0,
                b's' => 1.0,
                _ => return None,
            };
            let amount = number.parse::<f64>().ok()?;
            if !amount.is_finite() || amount < 0.0 {
                return None;
            }
            total += amount * scale;
            number.clear();
            seen = true;
        }
        if !number.is_empty() || !seen {
            return None;
        }
        total
    } else {
        let seconds = util::integer(&value["seconds"])? as f64;
        seconds + value["nanos"].as_f64().unwrap_or(0.0) / 1_000_000_000.0
    };
    (seconds.is_finite() && seconds > 0.0 && seconds <= 7.0 * 86400.0)
        .then(|| (seconds * 1000.0).ceil() as u64)
}
pub fn retry_delay(value: &Value) -> Option<u64> {
    object(value)["details"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|detail| {
            let retry = detail["@type"]
                .as_str()
                .is_some_and(|kind| kind.ends_with("google.rpc.RetryInfo"))
                .then(|| duration(&detail["retryDelay"]))
                .flatten();
            let quota = detail["@type"]
                .as_str()
                .is_some_and(|kind| kind.ends_with("google.rpc.ErrorInfo"))
                .then(|| duration(&detail["metadata"]["quotaResetDelay"]))
                .flatten();
            retry.into_iter().chain(quota).max()
        })
        .max()
}
fn reset(value: &Value) -> Option<i64> {
    [
        value.get("reset_at"),
        value.get("resetAt"),
        object(value).get("reset_at"),
        object(value).get("resetAt"),
    ]
    .into_iter()
    .flatten()
    .filter_map(util::integer)
    .filter(|at| {
        *at > 0
            && *at <= (1_i64 << 53) - 1
            && chrono::DateTime::from_timestamp_millis(*at).is_some()
    })
    .chain(
        retry_delay(value)
            .and_then(|delay| Some(util::now().ok()?.saturating_add(i64::try_from(delay).ok()?))),
    )
    .max()
}

fn has_reason(value: &Value, expected: &str) -> bool {
    object(value)["details"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|detail| detail["reason"].as_str() == Some(expected))
}

fn has_validation_url(value: &Value) -> bool {
    object(value)["details"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|detail| {
            detail["metadata"]["validation_url"]
                .as_str()
                .or_else(|| detail["metadata"]["validationUrl"].as_str())
                .is_some_and(|url| !url.trim().is_empty())
        })
}

pub fn is_account_action(error: &Error) -> bool {
    matches!(
        error.code.as_deref(),
        Some(
            "antigravity_verification_required"
                | "antigravity_service_restricted"
                | "antigravity_account_action"
                | "usage_verification_required"
        )
    )
}

pub fn is_verification_required(error: &Error) -> bool {
    matches!(
        error.code.as_deref(),
        Some("antigravity_verification_required" | "usage_verification_required")
    )
}

pub fn upstream(status: u16, value: &Value) -> Error {
    let own = marker(value);
    let message = text(value);
    let code = numeric_code(value);
    let semantic = util::text(object(value), &["status"]);
    let projected = code
        .and_then(|c| u16::try_from(c).ok())
        .filter(|c| (400..=599).contains(c));
    let status = if status >= 400 {
        status
    } else {
        projected.unwrap_or(match semantic.as_str() {
            "RESOURCE_EXHAUSTED" => 429,
            "UNAUTHENTICATED" => 401,
            "PERMISSION_DENIED" => 403,
            "NOT_FOUND" => 404,
            "UNAVAILABLE" => 503,
            "INVALID_ARGUMENT" => 400,
            _ => 502,
        })
    };
    let verification_required = own == "antigravity_verification_required"
        || own == "usage_verification_required"
        || has_reason(value, "VALIDATION_REQUIRED")
        || (status == 403
            && (has_validation_url(value) || message.contains("verify your account")));
    let service_restricted =
        own == "antigravity_service_restricted" || has_reason(value, "TOS_VIOLATION");
    let (status, tag, detail) = if matches!(
        own.as_str(),
        "credential_conflict"
            | "local_precondition"
            | "plugin_resource_limit"
            | "aborted"
            | "antigravity_cli_missing"
            | "antigravity_cli_invalid"
            | "antigravity_cli_outdated"
    ) {
        let msg = util::text(value, &["message"]);
        let fallback_msg = if msg.is_empty() {
            "Antigravity 当前操作缺少必要条件（请检查官方 agy CLI 安装状态）"
        } else {
            // 仅保留宿主本地前置提示
            "Antigravity 当前操作缺少必要条件或超过资源限制"
        };
        (status, own.as_str(), fallback_msg)
    } else if own == "invalid_prompt" {
        let host_msg = util::text(value, &["message"]);
        let safe_msg = if host_msg.starts_with("官方 Antigravity CLI ")
            || host_msg.starts_with("Antigravity 官方 CLI ")
        {
            host_msg
        } else {
            "官方 Antigravity CLI 拒绝了本次请求内容（输入格式或附件无效），请调整输入内容或开启新对话后重试".to_string()
        };
        let mut err = Error::http(400, safe_msg).with_code("invalid_prompt");
        err.upstream_code = code;
        return err;
    } else if matches!(
        own.as_str(),
        "account_model_unavailable"
            | "account_model_permissions_unknown"
            | "model_not_available_for_account"
    ) {
        let host_msg = util::text(value, &["message"]);
        let safe_msg = if host_msg.starts_with("当前 Antigravity 账号不支持") {
            host_msg
        } else {
            "当前 Antigravity 账号不支持所选模型（可能受账号套餐或官方权限限制），请在账号模型列表核对".to_string()
        };
        let mut err = Error::http(400, safe_msg).with_code(own.as_str());
        err.upstream_code = code;
        return err;
    } else if own == "usage_unavailable" {
        let host_msg = util::text(value, &["message"]);
        let safe_msg = if host_msg.starts_with("官方 agy 额度查询命令") {
            host_msg
        } else {
            "官方 agy 额度查询命令暂不支持该账号档位，不影响正常对话使用".to_string()
        };
        let mut err = Error::http(status.min(599), safe_msg).with_code("usage_unavailable");
        err.upstream_code = code;
        return err;
    } else if own == "antigravity_scope_relogin"
        || message.contains("insufficient authentication scopes")
        || message.contains("access_token_scope_insufficient")
    {
        (
            401,
            "antigravity_scope_relogin",
            "该旧账号凭证缺少官方新版 Antigravity CLI 所需权限，请在账号列表中重新登录一次以补齐权限",
        )
    } else if own == "antigravity_content_blocked" || content_blocked(value) {
        (
            400,
            "antigravity_content_blocked",
            "Antigravity 内容策略拒绝了本次请求",
        )
    } else if own == "antigravity_quota"
        || message.contains("resource_exhausted")
        || message.contains("quota pool exhausted")
        || status == 429
    {
        let host_msg = util::text(value, &["message"]);
        let safe_msg = if host_msg.starts_with("Antigravity 组织共享额度池已耗尽")
            || host_msg.starts_with("Antigravity 账号 AI Credits 余额不足")
        {
            host_msg
        } else if message.contains("quota pool exhausted") {
            "Antigravity 组织共享额度池已耗尽（未开启超额计费），请等待重置、联系管理员开启超额或切换账号".to_string()
        } else {
            "Antigravity 当前模型额度或请求窗口受限，请等待重置".to_string()
        };
        let mut err = Error::http(429, safe_msg).with_code("antigravity_quota");
        err.upstream_code = code;
        err.reset_at = reset(value);
        return err;
    } else if own == "antigravity_credentials" || status == 401 {
        (
            401,
            "antigravity_credentials",
            "Antigravity 登录凭据已失效，请续期或重新授权",
        )
    } else if verification_required {
        (
            403,
            "antigravity_verification_required",
            "Antigravity 要求完成官方账号验证，请在官方页面处理；自动续期无法解除",
        )
    } else if service_restricted {
        (
            403,
            "antigravity_service_restricted",
            "Antigravity 已限制该账号服务，请在官方页面处理；自动续期无法解除",
        )
    } else if own == "antigravity_account_action" {
        (
            403,
            "antigravity_account_action",
            "Antigravity 要求官方账号验证或已限制服务，请在官方页面处理；自动续期无法解除",
        )
    } else if own == "antigravity_eligibility" || status == 403 {
        let host_msg = util::text(value, &["message"]);
        let detail = if host_msg.starts_with("Google 判定当前出口地区")
            || message.contains("unsupported country")
            || message.contains("unsupported region")
            || message.contains("user location is not supported")
        {
            "Google 判定当前出口地区不支持 Antigravity：请将账号代理切换到 Google 支持的地区，或关闭指向不支持地区的代理"
        } else {
            "官方报告该账号不符合 Antigravity 使用资格，请在官方页面确认账号状态"
        };
        (403, "antigravity_eligibility", detail)
    } else if own == "antigravity_transient"
        || [
            "unavailable",
            "internal",
            "deadline_exceeded",
            "overloaded",
            "try again",
            "timeout",
        ]
        .iter()
        .any(|term| message.contains(term))
    {
        (
            status,
            "antigravity_transient",
            "Antigravity 上游暂时不可用，请稍后重试",
        )
    } else {
        (
            status,
            "antigravity_upstream",
            "Antigravity 上游未接受本次请求",
        )
    };
    let mut error = Error::http(status.min(599), detail).with_code(tag);
    error.upstream_code = code;
    if tag == "antigravity_quota" {
        error.reset_at = reset(value);
    }
    if matches!(tag, "antigravity_credentials" | "antigravity_eligibility") {
        error.credential_scope = Some("account".into());
    }
    error
}

pub fn classify(status: u16, value: &Value) -> Value {
    let error = upstream(status, value);
    let kind = match error.code.as_deref() {
        Some("antigravity_quota") => "quota_limited",
        Some("antigravity_credentials" | "antigravity_eligibility") => "token_expired",
        Some("antigravity_content_blocked") => "content_blocked",
        _ => "fatal",
    };
    json!({ "kind": kind, "status": error.status, "message": error.message,
        "upstream_code": error.upstream_code, "reset_at": error.reset_at })
}

pub fn advice(params: &Value) -> Value {
    if params["attempt"].as_u64().unwrap_or(0) >= params["budget"].as_u64().unwrap_or(0) {
        return Value::Null;
    }
    let body = &params["body"];
    let error = upstream(params["status"].as_u64().unwrap_or(502) as u16, body);
    let delay = if error.code.as_deref() == Some("antigravity_transient") {
        Some(10_000)
    } else if error.code.as_deref() == Some("antigravity_quota") {
        reset(body)
            .and_then(|at| {
                let remaining = at.saturating_sub(util::now().ok()?);
                (remaining > 0).then_some(remaining as u64)
            })
            .or_else(|| {
                body["retryAfterSecs"]
                    .as_u64()
                    .filter(|s| *s > 0 && *s <= 7 * 86400)
                    .map(|s| s.saturating_mul(1000))
            })
    } else {
        None
    };
    delay
        .map(|delay| json!({ "delay_ms": delay, "reason": "Antigravity 要求等待后重试" }))
        .unwrap_or(Value::Null)
}

pub fn retry(params: &Value) -> Value {
    let policy = upstream(
        params["status"].as_u64().unwrap_or(502) as u16,
        &params["body"],
    );
    if local(&policy) {
        return json!({ "action": "stop", "reason": "本次请求缺少必要条件，不能自动重发" });
    }
    let advice = advice(params);
    if advice.is_null() {
        json!({ "action": "default" })
    } else {
        json!({ "action": "retry", "delay_ms": advice["delay_ms"], "reason": advice["reason"] })
    }
}

pub fn transport(error: Error) -> Error {
    match error.code.as_deref() {
        Some("aborted") => Error::http(499, "Antigravity 请求已取消").with_code("aborted"),
        Some("forbidden") => {
            Error::http(403, "Antigravity 出网未获主程序授权").with_code("local_precondition")
        }
        Some("plugin_resource_limit") => Error::http(413, "Antigravity 请求超过主程序资源限制")
            .with_code("plugin_resource_limit"),
        Some("timeout") => {
            Error::http(504, "Antigravity 请求超时").with_code("antigravity_transient")
        }
        _ => Error::http(502, "Antigravity 网络请求失败，请检查已选择的出口代理")
            .with_code("antigravity_transport"),
    }
}

pub fn transport_failed(error: &Error) -> bool {
    error.code.as_deref() == Some("antigravity_transport")
        || (error.code.as_deref() == Some("antigravity_transient") && error.status == Some(504))
}

pub fn local(error: &Error) -> bool {
    matches!(
        error.code.as_deref(),
        Some(
            "credential_conflict"
                | "local_precondition"
                | "invalid_prompt"
                | "plugin_resource_limit"
                | "aborted"
                | "antigravity_cli_missing"
                | "antigravity_cli_invalid"
                | "antigravity_cli_outdated"
        )
    )
}
pub fn stream(error: &Error) -> Value {
    json!({ "error": { "message": error.message, "code": error.code,
        "status": error.status.unwrap_or(502), "upstream_code": error.upstream_code,
        "reset_at": error.reset_at, "type": "upstream_error" } })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserves_invalid_prompt_and_usage_unavailable_and_region_hint() {
        let bad = upstream(
            400,
            &json!({
                "code": "invalid_prompt",
                "message": "官方 Antigravity CLI 无法解析请求中的图片（image/jpeg）"
            }),
        );
        assert_eq!(bad.status, Some(400));
        assert_eq!(bad.code.as_deref(), Some("invalid_prompt"));
        assert!(local(&bad));
        assert!(bad.message.contains("image/jpeg"));

        let unavail = upstream(
            403,
            &json!({
                "code": "usage_unavailable",
                "message": "官方 agy 额度查询命令报告该账号不符合资格，但该账号套餐（Ultra 5X）可正常对话"
            }),
        );
        assert_eq!(unavail.status, Some(403));
        assert_eq!(unavail.code.as_deref(), Some("usage_unavailable"));
        assert!(unavail.message.contains("Ultra 5X"));

        let region = upstream(
            403,
            &json!({
                "code": "antigravity_eligibility",
                "message": "User location is not supported for the API use."
            }),
        );
        assert!(region.message.contains("切换到 Google 支持的地区"));

        let missing_model = upstream(
            400,
            &json!({
                "code": "account_model_unavailable",
                "message": "当前 Antigravity 账号不支持模型「claude-sonnet-5-5」（可能受账号套餐或官方权限限制），请在账号模型列表核对"
            }),
        );
        assert_eq!(missing_model.status, Some(400));
        assert_eq!(missing_model.code.as_deref(), Some("account_model_unavailable"));
        assert!(!local(&missing_model), "不支持当前模型应允许正常选路切换其他账号，不能标为 local stop");
        assert!(missing_model.message.contains("claude-sonnet-5-5"));
    }

    #[test]
    fn classifies_quota_pool_exhausted_and_preserves_host_message() {
        let raw_payload = json!({
            "message": "⚠ Quota pool exhausted. Contact your administrator to enable overages."
        });
        for raw_status in [200, 502] {
            let err = upstream(raw_status, &raw_payload);
            assert_eq!(err.status, Some(429));
            assert_eq!(err.code.as_deref(), Some("antigravity_quota"));
            assert!(err.message.contains("组织共享额度池已耗尽"));

            let classified = classify(raw_status, &raw_payload);
            assert_eq!(classified["kind"].as_str(), Some("quota_limited"));
            assert_eq!(classified["status"].as_u64(), Some(429));
            assert!(classified["message"]
                .as_str()
                .is_some_and(|m| m.contains("组织共享额度池已耗尽")));
        }

        let host_msg = "Antigravity 组织共享额度池已耗尽（未开启超额计费），请等待重置、联系管理员开启超额或切换账号";
        let preserved = upstream(
            429,
            &json!({
                "code": "antigravity_quota",
                "message": host_msg
            }),
        );
        assert_eq!(preserved.status, Some(429));
        assert_eq!(preserved.code.as_deref(), Some("antigravity_quota"));
        assert!(!local(&preserved));
        assert_eq!(preserved.message, host_msg);
    }
}
