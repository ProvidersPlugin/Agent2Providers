//! 所有网络均为固定主站HTTPS；错误不回显令牌、授权码或完整响应体。

use super::{endpoints, errors, jwt};
use agent2api_wasm_sdk::{http, json, Error, Result, Value};

pub struct Reply {
    pub status: u16,
    pub value: Value,
    pub edge_403: bool,
}

pub fn headers(token: &str, org: &str, mut extra: Value) -> Result<Value> {
    if !extra.is_object() {
        return Err(Error::new("请求头必须是JSON对象"));
    }
    if !token.is_empty() {
        extra["Authorization"] = json!(format!("Bearer {}", jwt::strip(token)));
    }
    if !org.is_empty() && org != "personal" {
        if org.len() > 256 || !org.is_ascii() || org.bytes().any(|byte| byte < 32 || byte == 127) {
            return Err(Error::http(400, "小浣熊组织身份无效，请重新导入登录态"));
        }
        extra["X-Org-Code"] = json!(org);
    }
    Ok(extra)
}
pub fn url(path: &str) -> Result<String> {
    if !(path.starts_with("/api/web/") || path.starts_with("/api/iam/v1/"))
        || path.contains('#')
        || path.contains('\\')
        || path.chars().any(char::is_control)
    {
        return Err(Error::http(400, "小浣熊请求路径无效"));
    }
    Ok(format!("{}{path}", endpoints::ORIGIN))
}
pub fn open(
    method: &str,
    path: &str,
    token: &str,
    org: &str,
    extra: Value,
    body: Option<&Value>,
) -> Result<http::Response> {
    let mut headers = headers(token, org, extra)?;
    if body.is_some() {
        headers["Content-Type"] = json!("application/json");
    }
    http::open(method, &url(path)?, headers, body).map_err(network_error)
}
fn network_error(mut error: Error) -> Error {
    error.message = "小浣熊网络请求未完成".into();
    error
}
pub fn open_timeout(
    method: &str,
    path: &str,
    token: &str,
    org: &str,
    extra: Value,
    body: Option<&Value>,
    timeout_ms: u64,
) -> Result<http::Response> {
    let mut headers = headers(token, org, extra)?;
    if body.is_some() {
        headers["Content-Type"] = json!("application/json");
    }
    http::open_timeout(method, &url(path)?, headers, body, timeout_ms).map_err(network_error)
}
pub fn read(response: http::Response, limit: usize) -> Result<Reply> {
    let status = response.status;
    let edge_403 = status == 403 && !response.header_values("x-tt-system-error").is_empty();
    let bytes = response.bytes(limit).map_err(|mut error| {
        error.message = "小浣熊响应读取失败或超过限制".into();
        error
    })?;
    let value = serde_json::from_slice(&bytes).map_err(|_| {
        if status == 403 {
            let empty = bytes.iter().all(u8::is_ascii_whitespace);
            return errors::edge_403_non_json(empty);
        }
        Error::http(
            if (400..600).contains(&status) {
                status
            } else {
                502
            },
            format!("小浣熊未返回有效JSON（HTTP {status}）"),
        )
    })?;
    Ok(Reply { status, value, edge_403 })
}
pub fn reply_error(reply: &Reply, secrets: &[&str]) -> Error {
    errors::upstream_reply(reply.status, &reply.value, reply.edge_403, secrets)
}
pub fn raw(
    method: &str,
    path: &str,
    token: &str,
    org: &str,
    extra: Value,
    body: Option<&Value>,
) -> Result<Reply> {
    read(
        open_timeout(method, path, token, org, extra, body, 30_000)?,
        4 * 1024 * 1024,
    )
}
pub fn data(reply: Reply, secrets: &[&str], require_code: bool) -> Result<Value> {
    if errors::failed(reply.status, &reply.value)
        || require_code && errors::code(&reply.value) != Some(0)
    {
        return Err(reply_error(&reply, secrets));
    }
    let data = reply
        .value
        .get("data")
        .filter(|value| !value.is_null())
        .cloned();
    Ok(data.unwrap_or(reply.value))
}
fn request_once(
    method: &str,
    path: &str,
    token: &str,
    org: &str,
    extra: Value,
    body: Option<&Value>,
    timeout_ms: u64,
) -> Result<Reply> {
    read(
        open_timeout(method, path, token, org, extra, body, timeout_ms)?,
        4 * 1024 * 1024,
    )
}
pub fn request_timeout(
    method: &str,
    path: &str,
    token: &str,
    org: &str,
    extra: Value,
    body: Option<&Value>,
    timeout_ms: u64,
) -> Result<Value> {
    let mut reply = request_once(method, path, token, org, extra.clone(), body, timeout_ms)?;
    if !token.is_empty() && errors::code(&reply.value) == Some(200_901) {
        super::iam::confirm(token)?;
        reply = request_once(method, path, token, org, extra, body, timeout_ms)?;
    }
    data(reply, &[token], false)
}
pub fn request(
    method: &str,
    path: &str,
    token: &str,
    org: &str,
    extra: Value,
    body: Option<&Value>,
) -> Result<Value> {
    let timeout = if path.starts_with("/api/web/points/v2/bills?") {
        25_000
    } else {
        20_000
    };
    request_timeout(method, path, token, org, extra, body, timeout)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reply_error_preserves_edge_403_and_200114_consistently() {
        let edge_reply = Reply {
            status: 403,
            value: json!({ "error": { "message": "edge denied" } }),
            edge_403: true,
        };
        let edge_err = reply_error(&edge_reply, &["token-secret"]);
        assert_eq!(edge_err.status, Some(403));
        assert_eq!(edge_err.code.as_deref(), Some(errors::CODE_EDGE_403));
        assert!(edge_err.message.contains("防火墙拦截"));

        let denied_reply = Reply {
            status: 403,
            value: json!({
                "error": {
                    "code": 200114,
                    "message": "当前请求无权访问模型服务",
                    "type": "invalid_request_error"
                }
            }),
            edge_403: false,
        };
        let denied_err = reply_error(&denied_reply, &["token-secret"]);
        assert_eq!(denied_err.status, Some(403));
        assert_eq!(
            denied_err.code.as_deref(),
            Some(errors::CODE_MODEL_SERVICE_DENIED)
        );
        assert_eq!(denied_err.upstream_code, Some(200_114));
    }
}
