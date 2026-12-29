//! 业务 GET 的 accessToken 在 query，POST 凭证在 body；绝不添加 Authorization。
//! 调试报文的 query/body/sgcookie 脱敏属于宿主边界，已报告，不改写上游鉴权规避。

use crate::{
    credentials::{self, Credentials},
    endpoints, errors, util,
};
use agent2api_wasm_sdk::{self as sdk, http, json, Error, Result, Value};

pub fn header<'a>(headers: &'a Value, name: &str) -> &'a str {
    headers
        .as_object()
        .into_iter()
        .flatten()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .and_then(|(_, value)| value.as_str())
        .unwrap_or("")
}

fn os() -> Result<&'static str> {
    match sdk::host("runtime.platform", json!({}))?.as_str() {
        Some("win") => Ok("windows"),
        Some("mac") => Ok("macos"),
        Some("linux") => Ok("linux"),
        _ => Err(Error::http(503, "主程序没有提供 Accio 所需的系统类型")),
    }
}

pub fn effective_utdid(credential: &Credentials) -> String {
    let device = credential.device.trim();
    if credentials::header_safe(device) {
        device.to_string()
    } else {
        format!(
            "desktop-{}",
            util::md5(if credential.user.is_empty() {
                &credential.access
            } else {
                &credential.user
            })
        )
    }
}

fn build_headers(os: &str) -> Value {
    json!({
        "Content-Type": "application/json",
        "Accept": "application/json",
        "Accept-Language": "en",
        "x-language": "en",
        "x-platform": "desktop",
        "x-os": os,
        "x-app-version": endpoints::VERSION,
        "x-package-region": endpoints::REGION,
        "User-Agent": endpoints::USER_AGENT
    })
}

fn build_chat_headers(os: &str, credential: &Credentials) -> Value {
    let mut headers = build_headers(os);
    headers["Accept"] = json!("text/event-stream");
    headers["appKey"] = json!(endpoints::APP_KEY);
    headers["version"] = json!(endpoints::VERSION);
    headers["utdid"] = json!(effective_utdid(credential));
    if !credential.sgcookie.is_empty() {
        headers["sgcookie"] = json!(credential.sgcookie);
    }
    headers
}

pub fn headers() -> Result<Value> {
    Ok(build_headers(os()?))
}

pub fn chat_headers(credential: &Credentials) -> Result<Value> {
    Ok(build_chat_headers(os()?, credential))
}

pub fn read(response: http::Response, secrets: &[&str], limit: usize) -> Result<Value> {
    let status = response.status;
    let mime = header(&response.headers, "content-type").to_ascii_lowercase();
    if header(&response.headers, "bxpunish") == "1"
        || mime.contains("text/html")
        || mime.contains("application/xhtml+xml")
    {
        return Err(Error::http(
            403,
            "Accio 返回网页验证或风控拦截，请在官方客户端确认账号状态",
        )
        .with_code("accio_challenge_required"));
    }
    let bytes = response.bytes(limit).map_err(errors::transport)?;
    let value: Value = serde_json::from_slice(&bytes).map_err(|_| {
        // 不回显未解析的响应正文，以免它含 query、凭证或一次性授权码。
        errors::upstream(status, "", "上游未返回有效 JSON", secrets)
    })?;
    let code = errors::code(&value);
    let message = errors::message(&value);
    let failed = value["success"] == false
        || !code.is_empty() && !matches!(code.as_str(), "0" | "200")
        || message.eq_ignore_ascii_case("NOT_LOGIN")
        || value.get("error").is_some_and(|error| {
            !matches!(error, Value::Null | Value::Bool(false))
                && error.as_str().is_none_or(|text| !text.is_empty())
        });
    if !(200..300).contains(&status) || failed {
        return Err(errors::upstream(status, &code, &message, secrets));
    }
    if !value.is_object() {
        return Err(Error::http(502, "Accio 上游没有返回有效对象"));
    }
    Ok(value)
}

pub fn data(value: Value) -> Value {
    value
        .get("data")
        .filter(|data| data.is_object())
        .cloned()
        .unwrap_or(value)
}

pub fn get(credential: &Credentials, path: &str) -> Result<Value> {
    let url = format!(
        "{}{}?accessToken={}",
        endpoints::GATEWAY,
        path,
        crate::util::query(&credential.access)
    );
    read(
        http::open("GET", &url, headers()?, None).map_err(errors::transport)?,
        &credential.secrets(),
        2 * 1024 * 1024,
    )
}

pub fn post_with_status(
    path: &str,
    headers: Value,
    body: &Value,
    secrets: &[&str],
) -> (Option<u16>, Result<Value>) {
    let response = match http::open(
        "POST",
        &format!("{}{path}", endpoints::GATEWAY),
        headers,
        Some(body),
    )
    .map_err(errors::transport)
    {
        Ok(response) => response,
        Err(error) => return (None, Err(error)),
    };
    let raw_status = response.status;
    (Some(raw_status), read(response, secrets, 4 * 1024 * 1024))
}

pub fn post(path: &str, body: &Value, secrets: &[&str]) -> Result<Value> {
    let (_, result) = post_with_status(path, headers()?, body, secrets);
    result
}

pub fn profile(credential: &Credentials) -> Result<Value> {
    // 当前客户端（国际站与国内站）的 userinfo 只读接口均使用 POST，参数名为 accessToken。
    // 仅旧部署明确拒绝该方法时尝试原 GET，其他错误不重复或改写鉴权方式。
    match post(
        endpoints::PROFILE,
        &json!({ "accessToken": credential.access }),
        &credential.secrets(),
    ) {
        Ok(value) => return Ok(data(value)),
        Err(error) if error.status == Some(405) => {}
        Err(error) => return Err(error),
    }
    get(credential, endpoints::PROFILE).map(data)
}

#[cfg(test)]
mod tests {
    use super::{build_chat_headers, build_headers, effective_utdid};
    use crate::{
        credentials::{self, Credentials},
        endpoints,
    };

    const BLOCKED_UA_TOKENS: &[&str] = &[
        "agent2api",
        "onechat",
        "undici",
        "go-http-client",
        "python",
    ];

    fn sample_credential(device: &str, sgcookie: &str) -> Credentials {
        Credentials {
            access: "probe-access-token".into(),
            refresh: String::new(),
            expires: None,
            user: "user-1062".into(),
            email: String::new(),
            name: String::new(),
            device: device.into(),
            sgcookie: sgcookie.into(),
        }
    }

    fn assert_safe_user_agent(ua: &str) {
        assert!(!ua.trim().is_empty());
        assert!(ua.contains("Mozilla/5.0"));
        assert!(ua.contains("Chrome/"));
        let lower = ua.to_ascii_lowercase();
        for blocked in BLOCKED_UA_TOKENS {
            assert!(
                !lower.contains(blocked),
                "User-Agent 不应包含黑名单特征 `{blocked}`: {ua}"
            );
        }
    }

    #[test]
    fn headers_use_generic_browser_user_agent_without_blocked_tokens() {
        assert_safe_user_agent(endpoints::USER_AGENT);

        let headers = build_headers("windows");
        assert_eq!(headers["User-Agent"].as_str(), Some(endpoints::USER_AGENT));
        assert_safe_user_agent(headers["User-Agent"].as_str().unwrap_or(""));
        assert_eq!(headers["x-package-region"].as_str(), Some(endpoints::REGION));
        assert_eq!(headers["x-app-version"].as_str(), Some(endpoints::VERSION));
        assert_eq!(headers["x-os"].as_str(), Some("windows"));
    }

    #[test]
    fn chat_headers_always_include_non_empty_utdid_and_safe_user_agent() {
        let with_device = sample_credential("desktop-fixed-utdid", "sg-cookie-1");
        let headers = build_chat_headers("windows", &with_device);
        assert_eq!(headers["Accept"].as_str(), Some("text/event-stream"));
        assert_eq!(headers["appKey"].as_str(), Some(endpoints::APP_KEY));
        assert_eq!(headers["version"].as_str(), Some(endpoints::VERSION));
        assert_eq!(headers["utdid"].as_str(), Some("desktop-fixed-utdid"));
        assert_eq!(headers["sgcookie"].as_str(), Some("sg-cookie-1"));
        assert_safe_user_agent(headers["User-Agent"].as_str().unwrap_or(""));

        let missing_device = sample_credential("   ", "");
        let fallback_headers = build_chat_headers("linux", &missing_device);
        let fallback_utdid = fallback_headers["utdid"].as_str().unwrap_or("");
        assert!(!fallback_utdid.is_empty());
        assert!(fallback_utdid.starts_with("desktop-"));
        assert!(credentials::header_safe(fallback_utdid));
        assert_eq!(fallback_utdid, effective_utdid(&missing_device));
        assert!(fallback_headers.get("sgcookie").is_none());
        assert_safe_user_agent(fallback_headers["User-Agent"].as_str().unwrap_or(""));
    }
}
