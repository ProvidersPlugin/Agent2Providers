//! 桌面端内置浏览器声明式网页抓登录结果解析（`login.webview-capture.v1`）。

use std::collections::BTreeMap;

use crate::Value;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CapturedCookie {
    pub name: String,
    pub value: String,
    pub domain: String,
    pub path: String,
    pub expiration_date: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CapturePayload {
    pub origin: String,
    pub cookies: Vec<CapturedCookie>,
    pub local_storage: BTreeMap<String, String>,
    pub user_agent: Option<String>,
}

/// 仅当对象严格符合 `{ origin: string, cookies: array, localStorage: object }` 形态时才返回 `Some`，
/// 避免误吞旧版登录窗口发来的回调载荷。
pub fn try_parse(value: &Value) -> Option<CapturePayload> {
    let map = value.as_object()?;
    let origin = map.get("origin")?.as_str()?.to_string();
    let raw_cookies = map.get("cookies")?.as_array()?;
    let raw_storage = map.get("localStorage")?.as_object()?;

    let mut cookies = Vec::with_capacity(raw_cookies.len());
    for row in raw_cookies {
        let name = row.get("name")?.as_str()?.to_string();
        let value = row.get("value")?.as_str()?.to_string();
        let domain = row
            .get("domain")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let path = row
            .get("path")
            .and_then(Value::as_str)
            .unwrap_or("/")
            .to_string();
        let expiration_date = row.get("expirationDate").and_then(Value::as_i64);
        cookies.push(CapturedCookie {
            name,
            value,
            domain,
            path,
            expiration_date,
        });
    }

    let mut local_storage = BTreeMap::new();
    for (key, value) in raw_storage {
        if let Some(text) = value.as_str() {
            local_storage.insert(key.clone(), text.to_string());
        }
    }

    let user_agent = map
        .get("userAgent")
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .map(str::to_string);

    Some(CapturePayload {
        origin,
        cookies,
        local_storage,
        user_agent,
    })
}

pub fn cookie_header(cookies: &[CapturedCookie]) -> String {
    cookies
        .iter()
        .map(|cookie| format!("{}={}", cookie.name, cookie.value))
        .collect::<Vec<_>>()
        .join("; ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::json;

    #[test]
    fn parses_declarative_capture_payload_and_ignores_legacy() {
        let declarative = json!({
            "origin": "https://chat.example.com",
            "cookies": [
                { "name": "sid", "value": "abc", "domain": "example.com", "path": "/", "expirationDate": 1900000000 },
                { "name": "csrf", "value": "xyz", "domain": "chat.example.com" }
            ],
            "localStorage": { "userToken": "tok123" },
            "userAgent": "Mozilla/5.0 (Windows NT 10.0; Win64; x64)"
        });
        let parsed = try_parse(&declarative).expect("should parse declarative payload");
        assert_eq!(parsed.origin, "https://chat.example.com");
        assert_eq!(parsed.cookies.len(), 2);
        assert_eq!(parsed.cookies[0].expiration_date, Some(1_900_000_000));
        assert_eq!(parsed.cookies[1].path, "/");
        assert_eq!(parsed.local_storage.get("userToken").map(String::as_str), Some("tok123"));
        assert_eq!(cookie_header(&parsed.cookies), "sid=abc; csrf=xyz");

        let legacy_deepseek = json!({
            "accessToken": "tok",
            "cookie": "sid=abc",
            "userAgent": "Mozilla/5.0"
        });
        assert!(try_parse(&legacy_deepseek).is_none());

        let legacy_monkey = json!({ "session": "s1", "expiresAt": 1234 });
        assert!(try_parse(&legacy_monkey).is_none());

        let legacy_dumate = json!({ "cookies": [], "webOrigin": "https://console.bce.baidu.com" });
        assert!(try_parse(&legacy_dumate).is_none());
    }
}
