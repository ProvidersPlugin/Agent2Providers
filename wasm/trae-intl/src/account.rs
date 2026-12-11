//! TRAE 国际版账号身份与公开视图：身份前缀 `trae-intl-<variant>-<uid>`，与国内版完全隔离。

use super::{credentials, util};
use agent2api_wasm_sdk::{self as sdk, json, Error, Result, Value};

pub fn identity(secret: &Value) -> String {
    let variant = credentials::variant(secret);
    let uid = util::scalar(&secret["uid"]);
    if !uid.is_empty() {
        return format!("trae-intl-{variant}-{uid}");
    }
    let token = util::text(secret, &["accessToken", "refreshToken"]);
    format!("trae-intl-{variant}-key-{}", util::digest(token.as_bytes()))
}

pub fn view(secret: &Value) -> Value {
    let token = util::text(secret, &["accessToken"]);
    let tail: String = token
        .chars()
        .rev()
        .take(4)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    let variant = credentials::variant(secret);
    let region = util::text(secret, &["region"]);
    let name = util::text(secret, &["name", "nickname"]);
    let mut value = json!({
        "name": if name.is_empty() {
            if region.is_empty() {
                "TRAE Global".to_string()
            } else {
                format!("TRAE Global ({region})")
            }
        } else {
            util::safe_text(&name, 100)
        },
        "uid": util::safe_text(&util::scalar(&secret["uid"]), 480),
        "nickname": util::safe_text(&util::text(secret, &["nickname"]), 100),
        "enterpriseId": util::safe_text(&util::scalar(&secret["enterpriseId"]), 480),
        "region": util::safe_text(&region, 64),
        "variant": variant,
        "tokenTail": tail,
        "hasRefreshToken": !util::text(secret, &["refreshToken"]).is_empty(),
        "canRefresh": !util::text(secret, &["refreshToken"]).is_empty(),
        "hasAccessToken": !token.is_empty(),
        "available": !token.is_empty(),
        "desktop": false
    });
    if let Some(at) = credentials::expiry(secret) {
        value["expiresAt"] = json!(at);
        value["expiresAtMs"] = json!(at);
    }
    value
}

pub fn normalized(mut secret: Value, source: &str, name: Option<&str>) -> Result<Value> {
    secret["source"] = json!(source);
    if let Some(name) = name.map(str::trim).filter(|v| !v.is_empty()) {
        secret["name"] = json!(util::safe_text(name, 100));
    }
    if let Some(at) = credentials::expiry(&secret) {
        secret["expiresAt"] = json!(at);
    }
    let id = identity(&secret);
    if id.len() > 512 || id.chars().any(char::is_control) {
        return Err(Error::http(400, "TRAE 国际版账号身份格式无效"));
    }
    Ok(json!({ "identity": id, "public": view(&secret), "secret": secret, "desktop": false }))
}

fn parse_text(text: &str) -> Result<Value> {
    let text = text.trim();
    if text.is_empty() {
        return Err(Error::http(400, "TRAE 国际版凭据内容为空"));
    }
    if text.len() > 256 * 1024 {
        return Err(Error::http(400, "TRAE 国际版凭据内容超过 256 KiB 上限"));
    }
    if text.starts_with('{') {
        serde_json::from_str(text).map_err(|_| Error::http(400, "TRAE 国际版凭据 JSON 格式无效"))
    } else {
        Ok(json!({ "accessToken": text }))
    }
}

pub fn normalize(params: &Value) -> Result<Value> {
    let source = &params["source"];
    let mut payload = match source["kind"].as_str() {
        Some("manual") => {
            let raw = &source["payload"];
            if let Some(index) = raw.get("methodIndex") {
                if !matches!(index.as_u64(), Some(1 | 2)) {
                    return Err(Error::http(400, "TRAE 国际版此登录方式必须从原授权入口发起"));
                }
                if !raw["inputs"].is_object() {
                    return Err(Error::http(400, "TRAE 国际版凭据表单输入必须是字段对象"));
                }
            }
            raw.get("inputs")
                .filter(|v| v.is_object())
                .unwrap_or(raw)
                .clone()
        }
        Some("file_text") => parse_text(source["content"].as_str().unwrap_or(""))?,
        Some("desktop") => {
            return Err(Error::http(
                503,
                "TRAE 国际版本机加密登录态尚无已授权导入能力，请使用浏览器登录或粘贴凭据 JSON",
            ))
        }
        _ => {
            return Err(Error::http(
                400,
                "TRAE 国际版仅接受手工凭据或 JSON 内容，不接受本机路径",
            ))
        }
    };
    if let Some(text) = payload.as_str() {
        payload = parse_text(text)?;
    }
    let embedded = util::text(&payload, &["credentialJson"]);
    if !embedded.is_empty() {
        payload = parse_text(&embedded)?;
    }
    let token = util::text(&payload, &["accessToken"]);
    if token.starts_with('{') {
        payload = parse_text(&token)?;
    }
    let mut secret = credentials::parse(&payload)?;
    if (util::text(&secret, &["uid"]).is_empty() || util::text(&secret, &["region"]).is_empty())
        && !util::text(&secret, &["accessToken"]).is_empty()
    {
        if let Ok(profile) = super::profile::fetch(&secret) {
            for key in ["uid", "nickname", "enterpriseId", "region", "apiHost"] {
                if util::text(&secret, &[key]).is_empty() && !util::text(&profile, &[key]).is_empty()
                {
                    secret[key] = profile[key].clone();
                }
            }
        }
    }
    normalized(
        credentials::parse(&secret)?,
        "manual",
        params["name"].as_str(),
    )
}

pub fn current() -> Result<Value> {
    let record = sdk::account()?;
    credentials::parse(&record["secret"])?;
    Ok(record)
}

pub fn unchanged(secret: &Value) -> Result<()> {
    if sdk::account()?["secret"] != *secret {
        return Err(
            Error::http(409, "TRAE 国际版账号凭据已被替换，未覆盖新的登录状态")
                .with_code("local_precondition"),
        );
    }
    Ok(())
}
