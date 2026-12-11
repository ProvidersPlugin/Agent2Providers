//! IAM平台身份只取user_info.id，sub不可当旧数字uid；仅200901触发一次iam/confirm。
//! RaccoonWork 附加服务条款通过 /api/iam/v1/products/work/access 检测并在需要时自动确认。

use super::{config, endpoints, errors, jwt, network};
use agent2api_wasm_sdk::{json, Error, Result, Value};

fn iam_code(value: &Value) -> Option<&str> {
    value
        .get("code")
        .or_else(|| value.pointer("/error/code"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|code| !code.is_empty())
}

fn iam_headers() -> Result<Value> {
    let mut headers = config::page(false)?;
    headers["Accept"] = json!("application/json");
    headers["Accept-Language"] = json!("zh");
    headers["X-Raccoon-Language"] = json!("zh");
    Ok(headers)
}

fn iam_auth_error(reply: &network::Reply) -> bool {
    reply.status == 401
        || matches!(
            iam_code(&reply.value),
            Some("AUTH_UNAUTHORIZED" | "AUTH_TOKEN_EXPIRED" | "TOKEN_EXPIRED" | "UNAUTHORIZED")
        )
        || errors::authentication(&reply.value)
}

fn confirm_work_agreement(token: &str) -> Result<()> {
    let reply = network::raw(
        "POST",
        &format!("{}/products/work/agreements/confirm", endpoints::IAM),
        token,
        "",
        iam_headers()?,
        None,
    )?;
    if (200..300).contains(&reply.status) && iam_code(&reply.value) == Some("OK") {
        return Ok(());
    }
    if iam_auth_error(&reply) {
        return Err(errors::upstream(401, &reply.value, &[token]));
    }
    let upstream = errors::upstream(reply.status, &reply.value, &[token]);
    Err(Error::http(
        upstream.status.unwrap_or(502),
        format!("自动确认小浣熊 RaccoonWork 附加服务条款失败：{}", upstream.message),
    ))
}

/// 检查并在需要时自动确认《商汤小浣熊 RaccoonWork 附加服务条款》。
/// 仅对 IAM 令牌生效；已同意时直接跳过，未同意时自动提交确认。
pub fn ensure_work_agreement(token: &str) -> Result<()> {
    if token.is_empty() || !jwt::iam(token) {
        return Ok(());
    }
    let reply = match network::raw(
        "GET",
        &format!("{}/products/work/access", endpoints::IAM),
        token,
        "",
        iam_headers()?,
        None,
    ) {
        Ok(reply) => reply,
        Err(_) => return Ok(()),
    };
    if iam_auth_error(&reply) {
        return Err(errors::upstream(401, &reply.value, &[token]));
    }
    let code = iam_code(&reply.value);
    if code == Some("AUTH_ACCOUNT_DISABLED") {
        return Err(errors::upstream(403, &reply.value, &[token]));
    }
    let ok = (200..300).contains(&reply.status) && code == Some("OK");
    let allowed = reply
        .value
        .pointer("/data/allowed")
        .or_else(|| reply.value.get("allowed"))
        .and_then(Value::as_bool);
    if ok && allowed == Some(true) {
        return Ok(());
    }
    let needs_agreement = (ok && allowed == Some(false))
        || code == Some("AGREEMENT_REQUIRED")
        || reply.status == 403;
    if needs_agreement {
        confirm_work_agreement(token)?;
    }
    Ok(())
}

pub fn confirm(token: &str) -> Result<()> {
    ensure_work_agreement(token)?;
    let mut headers = config::page(false)?;
    headers["Accept"] = json!("application/json");
    headers["X-Raccoon-Language"] = json!("zh");
    let reply = network::raw(
        "POST",
        &format!("{}/iam/confirm", endpoints::AUTH),
        token,
        "",
        headers,
        Some(&json!({})),
    )?;
    network::data(reply, &[token], true)?;
    Ok(())
}

pub fn profile(token: &str) -> Result<Value> {
    jwt::validate_iam(token)?;
    ensure_work_agreement(token)?;
    let path = format!("{}/user_info", endpoints::AUTH);
    let first = network::raw("GET", &path, token, "", config::page(false)?, None)?;
    let reply = if errors::code(&first.value) == Some(200_901) {
        confirm(token)?;
        network::raw("GET", &path, token, "", config::page(false)?, None)?
    } else {
        first
    };
    let profile = network::data(reply, &[token], true)?;
    if !profile["id"]
        .as_str()
        .is_some_and(|uid| !uid.trim().is_empty() && uid.len() <= 256)
    {
        return Err(Error::http(502, "小浣熊账号资料缺少平台用户ID"));
    }
    Ok(profile)
}
