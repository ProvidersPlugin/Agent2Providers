//! TRAE 国际版凭据归一与校验：只接受 `intl` / `solo-intl`，入口拒绝国内 `cn` / `solo`。

use super::{device, endpoints, util};
use agent2api_wasm_sdk::{json, Error, Result, Value};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};

pub const LEAD_MS: i64 = 24 * 3600 * 1000;
pub const MAX_AGE_MS: i64 = 15 * 24 * 3600 * 1000;

pub fn normalize_region(raw: &str) -> Option<String> {
    let value = raw.trim();
    if value.is_empty()
        || value.eq_ignore_ascii_case("auto")
        || value.len() > 64
        || value.chars().any(char::is_control)
    {
        None
    } else {
        Some(value.to_string())
    }
}

pub fn region(secret: &Value) -> String {
    normalize_region(&util::scalar(&secret["region"])).unwrap_or_default()
}

pub fn variant(secret: &Value) -> &'static str {
    if secret["variant"] == "solo-intl" {
        "solo-intl"
    } else {
        "intl"
    }
}

pub fn check_variant(value: &str) -> Result<&'static str> {
    match value.trim().to_ascii_lowercase().as_str() {
        "cn" | "solo" => Err(Error::http(
            400,
            "Trae 国内版账号不能使用国际版提供商，请改用 Trae（国内版）",
        )),
        "solo-intl" => Ok("solo-intl"),
        "" | "intl" | "global" => Ok("intl"),
        _ => Ok("intl"),
    }
}

pub fn parse(payload: &Value) -> Result<Value> {
    let mut payload = payload;
    for key in ["pluginSecret", "secret"] {
        if payload[key].is_object() {
            payload = &payload[key];
        }
    }
    let auth = payload
        .get("auth")
        .filter(|v| v.is_object())
        .unwrap_or(payload);
    let pick = |keys: &[&str]| {
        let value = util::text(auth, keys);
        if value.is_empty() {
            util::text(payload, keys)
        } else {
            value
        }
    };
    let empty = Value::Null;
    let profile = payload
        .get("account")
        .filter(|v| v.is_object())
        .unwrap_or(&empty);
    if !auth.is_object() {
        return Err(Error::http(400, "TRAE 国际版凭据必须是 JSON 对象"));
    }
    let mut out = json!({ "variant": check_variant(&pick(&["variant"]))? });
    for field in [
        "accessToken",
        "refreshToken",
        "machineId",
        "deviceId",
        "authClientId",
    ] {
        let text = if field == "authClientId" {
            pick(&["authClientId", "ClientID", "clientId"])
        } else {
            pick(&[field])
        };
        if !text.is_empty() {
            out[field] = json!(util::header(
                &text,
                if field.ends_with("Token") { 16384 } else { 256 }
            )?);
        }
    }
    for field in [
        "accessToken",
        "refreshToken",
        "machineId",
        "deviceId",
        "authClientId",
        "devicePublicKey",
        "devicePrivateKey",
    ] {
        if [auth.get(field), payload.get(field)]
            .into_iter()
            .flatten()
            .any(|v| !v.is_null() && !v.is_string())
        {
            return Err(Error::http(400, "TRAE 国际版凭据、设备标识和密钥必须是文本"));
        }
    }
    if util::text(&out, &["accessToken", "refreshToken"]).is_empty() {
        return Err(Error::http(
            400,
            "TRAE 国际版凭据缺少 accessToken 或 refreshToken",
        ));
    }
    let host = pick(&["apiHost", "host", "Host"]);
    if !host.is_empty() {
        let normalized = host.trim().trim_end_matches('/');
        let normalized = if normalized.contains("://") {
            normalized.to_string()
        } else {
            format!("https://{normalized}")
        };
        let allowed = [
            endpoints::ACCOUNT,
            endpoints::AGENT_SG,
            endpoints::AGENT_US,
            endpoints::PAY_SG,
            endpoints::PAY_US,
            endpoints::WEB,
        ];
        if allowed.contains(&normalized.as_str()) {
            out["apiHost"] = json!(normalized);
        }
    }
    let domain = pick(&["domain"]);
    if !domain.is_empty() {
        let domain = domain.trim_start_matches("https://").trim_end_matches('/');
        if domain.ends_with("trae.cn") || domain.ends_with("trae.com.cn") {
            return Err(Error::http(400, "TRAE 国际版不接受国内域名凭据"));
        }
        if domain == "trae.ai" || domain.ends_with(".trae.ai") {
            out["domain"] = json!(domain);
        }
    }
    let region = [
        profile.get("region"),
        profile.get("aiRegion"),
        auth.get("region"),
        auth.get("aiRegion"),
        payload.get("region"),
        payload.get("aiRegion"),
    ]
    .into_iter()
    .flatten()
    .map(util::scalar)
    .find_map(|v| normalize_region(&v));
    if let Some(region) = region {
        out["region"] = json!(region);
    }
    for field in ["uid", "enterpriseId", "nickname"] {
        let value = [profile.get(field), auth.get(field), payload.get(field)]
            .into_iter()
            .flatten()
            .map(util::scalar)
            .find(|v| !v.is_empty())
            .unwrap_or_default();
        if value.len() > 480 || value.chars().any(char::is_control) {
            return Err(Error::http(400, "TRAE 国际版账号资料格式无效"));
        }
        if !value.is_empty() {
            out[field] = json!(value);
        }
    }
    let public = pick(&["devicePublicKey"]);
    let private = pick(&["devicePrivateKey"]);
    device::validate(&public, &private)?;
    if !public.is_empty() {
        out["devicePublicKey"] = json!(public);
        out["devicePrivateKey"] = json!(private);
    }
    if let Some(at) = ["expiresAt", "expiresAtMs", "TokenExpireAt", "tokenExpireAt"]
        .iter()
        .find_map(|key| util::millis(&auth[*key]))
        .or_else(|| {
            ["expiresAt", "expiresAtMs", "TokenExpireAt", "tokenExpireAt"]
                .iter()
                .find_map(|key| util::millis(&payload[*key]))
        })
    {
        out["expiresAt"] = json!(at);
    }
    for field in ["name", "source"] {
        let value = util::text(payload, &[field]);
        if !value.is_empty() {
            out[field] = json!(util::safe_text(&value, 100));
        }
    }
    Ok(out)
}

fn jwt(secret: &Value) -> Option<Value> {
    let token = secret["accessToken"].as_str()?;
    let payload = token.split('.').nth(1)?.trim_end_matches('=');
    if payload.len() > 24 * 1024 {
        return None;
    }
    let bytes = URL_SAFE_NO_PAD.decode(payload).ok()?;
    serde_json::from_slice(&bytes).ok()
}

pub fn expiry(secret: &Value) -> Option<i64> {
    let claims = jwt(secret).unwrap_or(Value::Null);
    ["exp", "TokenExpireAt", "tokenExpireAt"]
        .iter()
        .find_map(|field| util::millis(&claims[*field]))
        .or_else(|| util::millis(&secret["expiresAt"]))
}

pub fn needs_refresh_within(secret: &Value, now: i64, min_lead_ms: i64) -> bool {
    if util::text(secret, &["accessToken"]).is_empty() {
        return true;
    }
    let lead = LEAD_MS.max(min_lead_ms.max(0));
    expiry(secret).is_some_and(|at| at.saturating_sub(now) <= lead)
        || jwt(secret)
            .and_then(|claims| util::integer(&claims["iat"]))
            .filter(|at| *at > 0)
            .is_some_and(|at| now.saturating_sub(at.saturating_mul(1000)) >= MAX_AGE_MS)
}

pub fn needs_refresh(secret: &Value, now: i64) -> bool {
    needs_refresh_within(secret, now, 0)
}

pub fn token(secret: &Value) -> Result<String> {
    check_variant(&util::text(secret, &["variant"]))?;
    let token = util::header(&util::text(secret, &["accessToken"]), 16384)?;
    if token.is_empty() {
        return Err(super::errors::expired());
    }
    if let Some(at) = expiry(secret) {
        if at <= util::now()? {
            return Err(super::errors::expired());
        }
    }
    Ok(token)
}

pub fn binding(secret: &Value) -> String {
    let region = normalize_region(&util::scalar(&secret["region"]));
    util::digest(
        json!([
            variant(secret),
            secret["uid"],
            region,
            secret["apiHost"],
            secret["deviceId"],
            secret["machineId"],
            util::text(secret, &["accessToken"])
        ])
        .to_string()
        .as_bytes(),
    )
}

#[cfg(test)]
mod tests {
    use super::{binding, normalize_region, parse, region};
    use agent2api_wasm_sdk::json;

    #[test]
    fn normalize_region_treats_auto_and_empty_as_unset() {
        for raw in ["", "   ", "auto", "AUTO", " Auto "] {
            assert_eq!(normalize_region(raw), None, "raw={raw:?}");
        }
        assert_eq!(normalize_region("SG"), Some("SG".to_string()));
        assert_eq!(normalize_region(" US "), Some("US".to_string()));
    }

    #[test]
    fn parse_drops_auto_and_empty_region_and_preserves_explicit_region() {
        for raw in ["", "auto", "AUTO", " Auto "] {
            let parsed = parse(&json!({
                "accessToken": "tok_test_123",
                "region": raw
            }))
            .expect("parse should succeed");
            assert!(
                parsed.get("region").is_none(),
                "region {raw:?} should not be stored"
            );
            assert!(region(&parsed).is_empty());
        }

        let explicit = parse(&json!({
            "accessToken": "tok_test_123",
            "region": "US"
        }))
        .expect("parse should succeed");
        assert_eq!(explicit["region"], json!("US"));
        assert_eq!(region(&explicit), "US");

        let fallback = parse(&json!({
            "account": { "region": "auto" },
            "auth": { "accessToken": "tok_test_123", "region": "SG" }
        }))
        .expect("parse should succeed");
        assert_eq!(fallback["region"], json!("SG"));
    }

    #[test]
    fn binding_treats_auto_same_as_unset_region() {
        let unset = json!({ "accessToken": "tok_test_123", "uid": "u1" });
        let empty = json!({ "accessToken": "tok_test_123", "uid": "u1", "region": "" });
        let auto = json!({ "accessToken": "tok_test_123", "uid": "u1", "region": "auto" });
        assert_eq!(binding(&unset), binding(&empty));
        assert_eq!(binding(&unset), binding(&auto));
    }
}
