use agent2api_wasm_sdk::{
    self as sdk,
    desktop_launch::{self as launch, Change},
    json, Error, Result, Value,
};

use super::{account, credentials, refresh, util};

mod protobuf;

pub fn summary() -> Value {
    json!({ "version": 1, "clients": [
        { "id": "classic", "label": "Antigravity", "platform": "windows" },
        { "id": "ide", "label": "Antigravity IDE", "platform": "windows" },
        { "id": "cli", "label": "Antigravity CLI (agy)", "platform": "windows" },
        { "id": "cli-linux", "label": "Antigravity CLI (agy)", "platform": "linux" }
    ] })
}

pub fn check() -> Result<Value> {
    let context = launch::context()?;
    if !matches!(context["client"].as_str(), Some("classic" | "ide" | "cli" | "cli-linux")) {
        return Err(Error::unsupported());
    }
    let record = sdk::account()?;
    let secret = credentials::fields(&record["secret"]);
    let available = secret["desktopReadOnly"] != true
        && record["public"]["desktopReadOnly"] != true
        && record["public"]["needsRelogin"] != true
        && !util::text(secret, &["refreshToken", "refresh_token"]).is_empty();
    Ok(launch::ready(
        available,
        if available {
            ""
        } else {
            "该账号没有可切换的完整凭证，请重新登录或导入完整凭证"
        },
    ))
}

pub fn prepare() -> Result<Value> {
    let context = launch::context()?;
    let client = context["client"].as_str().ok_or_else(Error::unsupported)?;
    if !matches!(client, "classic" | "ide" | "cli" | "cli-linux") || context["preparing"] != true {
        return Err(Error::unsupported());
    }
    let before = account::current()?;
    let before_secret = credentials::parse(&before["secret"])?;
    let force = credentials::expiry(&before_secret).is_none();
    let record = refresh::ensure(force, Some(&before["secret"]))?;
    let secret = credentials::parse(&record["secret"])?;
    if secret["desktopReadOnly"] == true || record["public"]["desktopReadOnly"] == true {
        return Err(Error::http(409, "只读本机引用不能切换到另一账号"));
    }
    let email = util::text(&secret, &["email", "userId"]);
    if client == "ide" && !valid_email(&email) {
        return Err(Error::http(
            409,
            "该账号缺少邮箱，无法准备 Antigravity IDE 登录状态，请重新通过官方登录授权",
        ));
    }
    let expires = credentials::expiry(&secret)
        .filter(|at| *at > util::now().unwrap_or(i64::MAX))
        .ok_or_else(|| Error::http(409, "账号凭证有效期不可确认，请刷新凭证后重试"))?;
    let token = credentials::token(&secret)?;
    let refresh = util::text(&secret, &["refreshToken"]);
    let id_token = util::header(&util::text(&secret, &["idToken", "id_token"]), 16_384)?;
    let changes = if client == "cli-linux" {
        let expiry = chrono::DateTime::from_timestamp_millis(expires)
            .ok_or_else(|| Error::new("账号凭证有效期无效"))?
            .to_rfc3339_opts(chrono::SecondsFormat::Micros, true);
        let payload = json!({
            "token": {
                "access_token": token,
                "token_type": "Bearer",
                "refresh_token": refresh,
                "expiry": expiry,
            },
            "auth_method": "consumer",
            "id_token": if id_token.is_empty() { Value::Null } else { json!(id_token) },
            "id_token_email": if email.is_empty() { Value::Null } else { json!(email) },
        });
        vec![
            Change {
                resource: "oauth".into(),
                value: payload,
            },
            Change {
                resource: "unified_session".into(),
                value: Value::Bool(false),
            },
        ]
    } else if matches!(client, "classic" | "cli") {
        let expiry = chrono::DateTime::from_timestamp_millis(expires)
            .ok_or_else(|| Error::new("账号凭证有效期无效"))?
            .to_rfc3339_opts(chrono::SecondsFormat::Micros, true);
        let mut payload = json!({ "token": {
            "access_token": token, "token_type": "Bearer", "refresh_token": refresh, "expiry": expiry,
        }, "auth_method": "consumer" });
        if !email.is_empty() {
            payload["id_token_email"] = json!(email);
        }
        if !id_token.is_empty() {
            payload["id_token"] = json!(id_token);
            if serde_json::to_vec(&payload).is_ok_and(|bytes| bytes.len() > 2560) {
                if let Some(fields) = payload.as_object_mut() {
                    fields.remove("id_token");
                }
            }
        }
        vec![
            Change {
                resource: "oauth".into(),
                value: payload,
            },
            Change {
                resource: "unified_session".into(),
                value: Value::Bool(false),
            },
            Change {
                resource: "unified_oauth".into(),
                value: Value::Null,
            },
        ]
    } else {
        let previous = launch::existing("state")?;
        let value = protobuf::state(
            &previous,
            &token,
            &refresh,
            expires / 1000,
            &email,
            &util::text(&secret, &["projectId", "project_id"]),
            &id_token,
        )?;
        vec![Change {
            resource: "state".into(),
            value,
        }]
    };
    account::unchanged(&record["secret"])?;
    launch::plan(client, record["secret"].clone(), changes)
}

fn valid_email(email: &str) -> bool {
    email.len() <= 480
        && !email.chars().any(char::is_whitespace)
        && email
            .split_once('@')
            .is_some_and(|(name, domain)| !name.is_empty() && !domain.is_empty() && !domain.contains('@'))
}
