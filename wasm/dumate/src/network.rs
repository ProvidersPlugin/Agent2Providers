use agent2api_wasm_sdk::{http, json, Error, Result, Value};

use crate::{credentials::Cookies, endpoints, errors};

const DESKTOP_VERSION: &str = "1.0.100";
const DESKTOP_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) qianfan-desktop-app/1.0.100 Chrome/150.0.7871.114 Electron/43.1.1 Safari/537.36";

pub fn web_headers(cookie: &Cookies, origin: &str) -> Value {
    let mut headers = json!({ "Cookie": cookie.header, "Accept": "application/json, text/plain, */*",
        "Accept-Language": "zh-CN,zh;q=0.9", "X-Dumate-Client-Type": "web",
        "Referer": format!("{origin}/app"), "Origin": origin,
        "Content-Type": "application/json",
        "User-Agent": "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0 Safari/537.36" });
    if let Some(csrf) = cookie.values.get("bce-user-info") {
        headers["csrftoken"] = json!(csrf);
    }
    headers
}

// 活动写动作（目前仅签到）需整套桌面客户端形状头；单变量隔离实测缺一不可，
// 只读端点与其它接口保持 web 形状（见 wearetheone777/dumate2api#30）。
fn desktop_activity_headers(cookie: &Cookies, origin: &str) -> Value {
    let mut headers = web_headers(cookie, origin);
    headers["X-Dumate-Client-Type"] = json!("desktop");
    headers["dumate-version"] = json!(DESKTOP_VERSION);
    headers["User-Agent"] = json!(DESKTOP_UA);
    headers["X-Requested-With"] = json!("XMLHttpRequest");
    headers["X-Dumate-Device-Id"] = json!(format!(
        "1|windows.{}",
        crate::util::digest(&format!("dumate-desktop-device:{}", cookie.header))
    ));
    headers
}

fn request_headers(method: &str, path: &str, cookie: &Cookies, origin: &str) -> Value {
    if method.eq_ignore_ascii_case("POST") && path == endpoints::BONUS {
        desktop_activity_headers(cookie, origin)
    } else {
        web_headers(cookie, origin)
    }
}

pub fn gateway_headers(token: &str, tools: bool) -> Value {
    let mut headers = json!({ "Authorization": format!("Bearer {token}"),
        "Content-Type": "application/json", "Accept": "text/event-stream",
        "X-Dumate-Client-Type": "web", "X-Dumate-Account-Id": "global" });
    if tools {
        headers["X-Appbuilder-From"] = json!("openclaw");
    }
    headers
}

struct RawResponse {
    status: u16,
    retry_after: Option<u64>,
    value: Value,
}

fn read_raw(response: http::Response) -> Result<RawResponse> {
    let status = response.status;
    let retry_after = response
        .header_values("retry-after")
        .first()
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|seconds| *seconds <= 7 * 86_400);
    let bytes = response.bytes(4 * 1024 * 1024)?;
    let value = serde_json::from_slice::<Value>(&bytes).map_err(|_| {
        let status = if (400..600).contains(&status) {
            status
        } else {
            502
        };
        let error = Error::http(
            status,
            format!("百度搭子接口未返回有效 JSON（HTTP {status}），请核对登录状态"),
        );
        if status == 401 {
            error.with_code("dumate_session_expired")
        } else {
            error
        }
    })?;
    Ok(RawResponse {
        status,
        retry_after,
        value,
    })
}

fn interpret(
    status: u16,
    retry_after: Option<u64>,
    value: Value,
    protected: &[String],
) -> Result<Value> {
    if !(200..300).contains(&status) || errors::failed(&value) {
        let mut error = errors::upstream(status, &value, protected);
        error.reset_at = crate::util::timestamp(&value["resetAt"])
            .or_else(|| crate::util::timestamp(&value["error"]["resetAt"]))
            .filter(|at| *at > agent2api_wasm_sdk::now());
        if matches!(
            error.code.as_deref(),
            Some("dumate_rate_limited" | "dumate_quota_exhausted")
        ) && error.reset_at.is_none()
        {
            error.reset_at = retry_after
                .and_then(|seconds| i64::try_from(seconds).ok())
                .and_then(|seconds| seconds.checked_mul(1000))
                .and_then(|milliseconds| crate::util::now().ok()?.checked_add(milliseconds));
        }
        return Err(error);
    }
    Ok(value)
}

pub fn read(response: http::Response, protected: &[String]) -> Result<Value> {
    let raw = read_raw(response)?;
    interpret(raw.status, raw.retry_after, raw.value, protected)
}

pub fn data(value: Value) -> Value {
    value
        .get("result")
        .or_else(|| value.get("data"))
        .cloned()
        .unwrap_or(value)
}

fn fallback_origin(origin: &str) -> Option<&'static str> {
    (origin == endpoints::WEB).then_some(endpoints::WEB_BAIDU)
}

fn is_gateway_forbidden(status: u16, value: &Value) -> bool {
    if status != 403 {
        return false;
    }
    let Some(object) = value.as_object() else {
        return false;
    };
    let forbidden = object
        .get("error")
        .and_then(Value::as_str)
        .is_some_and(|text| text.trim().eq_ignore_ascii_case("forbidden"));
    forbidden
        && !["code", "message", "msg", "error_message", "detail", "reason"]
            .iter()
            .any(|key| object.get(*key).is_some_and(|v| !v.is_null() && v != ""))
}

fn open_web(
    method: &str,
    origin: &str,
    path: &str,
    cookie: &Cookies,
    body: Option<&Value>,
) -> Result<RawResponse> {
    let response = http::open_timeout(
        method,
        &format!("{origin}{path}"),
        request_headers(method, path, cookie, origin),
        body,
        20_000,
    )?;
    read_raw(response)
}

fn web_with<F>(origin: &str, protected: &[String], mut send: F) -> Result<Value>
where
    F: FnMut(&str) -> Result<RawResponse>,
{
    let raw = send(origin)?;
    if is_gateway_forbidden(raw.status, &raw.value) {
        if let Some(fallback) = fallback_origin(origin) {
            return send(fallback)
                .and_then(|retried| {
                    interpret(
                        retried.status,
                        retried.retry_after,
                        retried.value,
                        protected,
                    )
                    .map(data)
                })
                .map_err(|mut error| {
                    if error.status == Some(403)
                        && !error.message.contains("dumate.baidu.com")
                    {
                        error.message.push_str("（已尝试 dumate.baidu.com）");
                    }
                    error
                });
        }
    }
    interpret(raw.status, raw.retry_after, raw.value, protected).map(data)
}

pub fn web(
    method: &str,
    path: &str,
    cookie: &Cookies,
    body: Option<&Value>,
    protected: &[String],
) -> Result<Value> {
    let empty = json!({});
    let body = body.or_else(|| (method == "POST").then_some(&empty));
    web_with(&cookie.origin, protected, |origin| {
        open_web(method, origin, path, cookie, body)
    })
}

pub fn gateway(
    method: &str,
    path: &str,
    token: &str,
    body: Option<&Value>,
    protected: &[String],
) -> Result<Value> {
    let mut headers = gateway_headers(token, true);
    headers["Accept"] = json!("application/json");
    let response = http::open_timeout(
        method,
        &format!("{}{path}", endpoints::GATEWAY),
        headers,
        body,
        30_000,
    )?;
    read(response, protected).map(data)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn raw(status: u16, value: Value) -> RawResponse {
        RawResponse {
            status,
            retry_after: None,
            value,
        }
    }

    #[test]
    fn matches_only_bare_gateway_403_forbidden() {
        assert!(is_gateway_forbidden(403, &json!({ "error": "forbidden" })));
        assert!(is_gateway_forbidden(
            403,
            &json!({ "error": " Forbidden " })
        ));
        assert!(!is_gateway_forbidden(
            403,
            &json!({ "error": "forbidden", "code": 40301 })
        ));
        assert!(!is_gateway_forbidden(
            403,
            &json!({ "error": "forbidden", "message": "账号受限" })
        ));
        assert!(!is_gateway_forbidden(
            403,
            &json!({ "error": "forbidden", "msg": "无权限" })
        ));
        assert!(!is_gateway_forbidden(
            403,
            &json!({ "error": { "type": "permission_error", "message": "forbidden" } })
        ));
        assert!(!is_gateway_forbidden(
            403,
            &json!({ "code": 10003, "message": "forbidden" })
        ));
        assert!(!is_gateway_forbidden(401, &json!({ "error": "forbidden" })));
        assert!(!is_gateway_forbidden(500, &json!({ "error": "forbidden" })));
        assert!(!is_gateway_forbidden(200, &json!({ "error": "forbidden" })));
    }

    #[test]
    fn headers_follow_target_origin_and_preserve_cookie() -> Result<()> {
        let cookie = Cookies::parse(&json!({
            "cookie": "BDUSS=1234567890abcdef; STOKEN=stoken123"
        }))?;
        let headers = web_headers(&cookie, endpoints::WEB_BAIDU);
        assert_eq!(headers["Origin"], json!(endpoints::WEB_BAIDU));
        assert_eq!(
            headers["Referer"],
            json!(format!("{}/app", endpoints::WEB_BAIDU))
        );
        assert_eq!(headers["Cookie"], json!(cookie.header));
        assert_eq!(headers["X-Dumate-Client-Type"], json!("web"));
        assert_eq!(headers["Content-Type"], json!("application/json"));
        Ok(())
    }

    #[test]
    fn bonus_post_uses_desktop_activity_headers() -> Result<()> {
        let cookie = Cookies::parse(&json!({
            "cookie": "BDUSS=1234567890abcdef; STOKEN=stoken123; bce-user-info=csrf123"
        }))?;
        let headers = request_headers("POST", endpoints::BONUS, &cookie, endpoints::CONSOLE);
        assert_eq!(headers["X-Dumate-Client-Type"], json!("desktop"));
        assert_eq!(headers["dumate-version"], json!(DESKTOP_VERSION));
        assert_eq!(headers["User-Agent"], json!(DESKTOP_UA));
        assert_eq!(headers["X-Requested-With"], json!("XMLHttpRequest"));
        assert_eq!(headers["csrftoken"], json!("csrf123"));
        assert_eq!(headers["Origin"], json!(endpoints::CONSOLE));
        assert_eq!(headers["Referer"], json!(format!("{}/app", endpoints::CONSOLE)));
        let device = match headers["X-Dumate-Device-Id"].as_str() {
            Some(value) => value,
            None => "",
        };
        assert!(device.starts_with("1|windows."));
        let suffix = device.trim_start_matches("1|windows.");
        assert_eq!(suffix.len(), 64);
        assert!(suffix.bytes().all(|byte| byte.is_ascii_hexdigit()));
        Ok(())
    }

    #[test]
    fn only_bonus_post_uses_desktop_shape() -> Result<()> {
        let cookie = Cookies::parse(&json!({
            "cookie": "BDUSS=1234567890abcdef; STOKEN=stoken123"
        }))?;
        for (method, path) in [
            ("GET", endpoints::BONUS_INFO),
            ("GET", endpoints::QUOTA),
            ("GET", endpoints::USER),
            ("POST", "/api/dumate/activity/growth-plan/draw"),
        ] {
            let headers = request_headers(method, path, &cookie, endpoints::WEB_BAIDU);
            assert_eq!(headers["X-Dumate-Client-Type"], json!("web"));
            assert!(headers.get("dumate-version").is_none());
            assert!(headers.get("X-Requested-With").is_none());
            assert!(headers.get("X-Dumate-Device-Id").is_none());
        }
        Ok(())
    }

    #[test]
    fn desktop_device_id_is_stable_per_account() -> Result<()> {
        let first = Cookies::parse(&json!({
            "cookie": "BDUSS=1234567890abcdef; STOKEN=stoken123"
        }))?;
        let second = Cookies::parse(&json!({
            "cookie": "BDUSS=fedcba0987654321; STOKEN=stoken456"
        }))?;
        let one = request_headers("POST", endpoints::BONUS, &first, endpoints::WEB_BAIDU)
            ["X-Dumate-Device-Id"]
            .clone();
        let again = request_headers("POST", endpoints::BONUS, &first, endpoints::WEB_BAIDU)
            ["X-Dumate-Device-Id"]
            .clone();
        let other = request_headers("POST", endpoints::BONUS, &second, endpoints::WEB_BAIDU)
            ["X-Dumate-Device-Id"]
            .clone();
        assert_eq!(one, again);
        assert_ne!(one, other);
        Ok(())
    }

    #[test]
    fn retries_once_against_dumate_baidu_com_on_bare_403() -> Result<()> {
        let mut seen = Vec::new();
        let result = web_with(endpoints::WEB, &[], |origin| {
            seen.push(origin.to_string());
            if origin == endpoints::WEB {
                Ok(raw(403, json!({ "error": "forbidden" })))
            } else {
                Ok(raw(200, json!({ "code": 0, "result": true })))
            }
        })?;
        assert_eq!(result, json!(true));
        assert_eq!(seen, vec![endpoints::WEB, endpoints::WEB_BAIDU]);
        Ok(())
    }

    #[test]
    fn annotates_message_and_stops_when_fallback_also_returns_403() {
        let mut seen = Vec::new();
        let err = web_with(endpoints::WEB, &[], |origin| {
            seen.push(origin.to_string());
            Ok(raw(403, json!({ "error": "forbidden" })))
        });
        assert_eq!(seen, vec![endpoints::WEB, endpoints::WEB_BAIDU]);
        match err {
            Err(error) => {
                assert_eq!(error.status, Some(403));
                assert_eq!(error.code.as_deref(), Some("dumate_upstream"));
                assert!(error.message.contains("已尝试 dumate.baidu.com"));
            }
            Ok(_) => panic_free_fail("expected 403 error"),
        }
    }

    #[test]
    fn preserves_401_error_when_fallback_reports_session_expired() {
        let mut seen = Vec::new();
        let err = web_with(endpoints::WEB, &[], |origin| {
            seen.push(origin.to_string());
            if origin == endpoints::WEB {
                Ok(raw(403, json!({ "error": "forbidden" })))
            } else {
                Ok(raw(
                    401,
                    json!({ "code": 10001, "message": "登录已经过期" }),
                ))
            }
        });
        assert_eq!(seen, vec![endpoints::WEB, endpoints::WEB_BAIDU]);
        match err {
            Err(error) => {
                assert_eq!(error.status, Some(401));
                assert_eq!(error.code.as_deref(), Some("dumate_session_expired"));
                assert!(!error.message.contains("已尝试 dumate.baidu.com"));
            }
            Ok(_) => panic_free_fail("expected 401 error"),
        }
    }

    #[test]
    fn never_retries_business_403_non_403_console_or_baidu_origin() {
        for (origin, response) in [
            (
                endpoints::WEB,
                Ok(raw(
                    403,
                    json!({ "error": "forbidden", "code": 40301, "message": "账号受限" }),
                )),
            ),
            (
                endpoints::WEB,
                Ok(raw(401, json!({ "code": 10001, "message": "登录已经过期" }))),
            ),
            (
                endpoints::WEB,
                Ok(raw(502, json!({ "error": "bad_gateway" }))),
            ),
            (endpoints::WEB, Err(Error::new("network timeout"))),
            (
                endpoints::CONSOLE,
                Ok(raw(403, json!({ "error": "forbidden" }))),
            ),
            (
                endpoints::WEB_BAIDU,
                Ok(raw(403, json!({ "error": "forbidden" }))),
            ),
        ] {
            let mut count = 0usize;
            let mut slot = Some(response);
            let result = web_with(origin, &[], |_| {
                count += 1;
                slot.take()
                    .unwrap_or_else(|| Err(Error::new("unexpected extra attempt")))
            });
            assert!(result.is_err());
            assert_eq!(count, 1);
        }
    }

    fn panic_free_fail(reason: &str) {
        assert_eq!(reason, "");
    }
}
