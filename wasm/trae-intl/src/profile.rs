//! TRAE 国际版账号资料获取：提取权威 UID、昵称、区域（SG / US）与服务地址。

use super::{client, credentials, endpoints, headers, util};
use agent2api_wasm_sdk::{json, Error, Result, Value};

pub const IDENTITY_UNCONFIRMED: &str = "trae_oauth_identity_unconfirmed";

pub fn project(value: &Value) -> Value {
    let take = |keys: &[&str]| {
        keys.iter()
            .map(|key| util::scalar(&value[*key]))
            .find(|value| !value.is_empty())
            .unwrap_or_default()
    };
    json!({
        "uid": take(&["UserID", "userId", "uid", "UID", "user_id"]),
        "nickname": take(&["ScreenName", "screenName", "Nickname", "nickname", "Name", "name", "displayName"]),
        "enterpriseId": take(&["EnterpriseID", "enterpriseId", "TenantID", "tenantId"]),
        "region": credentials::normalize_region(&take(&["AIRegion", "aiRegion", "Region", "region"])).unwrap_or_default(),
        "apiHost": take(&["Host", "host", "ApiHost", "apiHost"]),
    })
}

pub fn fetch(secret: &Value) -> Result<Value> {
    let token = credentials::token(secret)?;
    let body = json!({ "ReqSource": "IDE", "IDEVersion": endpoints::IDE_VERSION });
    let mut last = None;
    for host in util::account_hosts(&util::text(secret, &["apiHost"]), false)? {
        match client::post(
            &format!("{host}{}", endpoints::PROFILE),
            headers::oauth(Some(&token)),
            &body,
        )
        .and_then(|reply| reply.accepted())
        {
            Ok(data) => {
                let mut source = None;
                for field in ["Result", "result"] {
                    if let Some(value) = data.get(field).filter(|value| !value.is_null()) {
                        if !value.is_object() || source.is_some_and(|previous| previous != value) {
                            return Err(unconfirmed());
                        }
                        source = Some(value);
                    }
                }
                let source = source.unwrap_or(&data);
                let mut projected = project(source);
                projected["uid"] = json!(authoritative_uid(source)?);
                return Ok(projected);
            }
            Err(error) => {
                last = Some(error);
            }
        }
    }
    Err(last.unwrap_or_else(|| Error::http(502, "TRAE 国际版账号资料未能读取")))
}

fn authoritative_uid(source: &Value) -> Result<String> {
    if !source.is_object() {
        return Err(unconfirmed());
    }
    let mut found: Option<String> = None;
    for field in ["UserID", "userId", "uid", "UID", "user_id"] {
        let Some(value) = source.get(field).filter(|value| !value.is_null()) else {
            continue;
        };
        let uid = match value {
            Value::String(text) if text.is_empty() => continue,
            Value::String(text) => text.clone(),
            Value::Number(number) => number
                .as_u64()
                .filter(|number| *number > 0)
                .map(|number| number.to_string())
                .ok_or_else(unconfirmed)?,
            _ => return Err(unconfirmed()),
        };
        if !valid_uid(&uid) || found.as_ref().is_some_and(|previous| previous != &uid) {
            return Err(unconfirmed());
        }
        found = Some(uid);
    }
    found.ok_or_else(unconfirmed)
}

fn valid_uid(uid: &str) -> bool {
    !uid.is_empty()
        && uid.len() <= 480
        && uid.trim() == uid
        && !uid.chars().any(char::is_control)
        && !matches!(uid, "unknown-intl" | "unknown-cn" | "solo-unknown")
}

pub fn unconfirmed() -> Error {
    Error::http(
        502,
        "TRAE 国际版授权后的真实账号身份未确认，未保存账号；请重新授权",
    )
    .with_code(IDENTITY_UNCONFIRMED)
}
