use agent2api_wasm_sdk::{
    self as sdk,
    desktop_launch::{self as launch, Change},
    json, Error, Result, Value,
};
use base64::Engine;

use super::{
    account,
    network::{self, text},
};

const FAMILY: &str = "zai";
const INACTIVE_FAMILY: &str = "bigmodel";
const ZAI_API_ORIGIN: &str = "https://api.z.ai";
const ZAI_ANTHROPIC_BASE: &str = "https://api.z.ai/api/anthropic";
const START_PLAN_ANTHROPIC_BASE: &str = "https://zcode.z.ai/api/v1/zcode-plan/anthropic";
const ZCODE_JWT_CLOCK_SKEW_MS: i64 = 30_000;

pub fn summary() -> Value {
    json!({
        "version": 1,
        "clients": [
            { "id": "zcode", "label": "ZCode", "platform": "windows" }
        ]
    })
}

pub fn jwt_user_id(token: &str) -> String {
    let Some(payload) = token.split('.').nth(1) else {
        return String::new();
    };
    let Ok(bytes) = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload.trim_end_matches('='))
    else {
        return String::new();
    };
    let Ok(value) = serde_json::from_slice::<Value>(&bytes) else {
        return String::new();
    };
    ["user_id", "userId", "sub", "id"]
        .iter()
        .find_map(|key| {
            let item = &value[*key];
            item.as_str()
                .map(str::trim)
                .filter(|id| !id.is_empty())
                .map(str::to_string)
                .or_else(|| item.as_u64().map(|id| id.to_string()))
        })
        .unwrap_or_default()
}

pub fn resolve_user_id(secret: &Value, jwt: &str) -> String {
    let uid = account::user(secret);
    if !uid.is_empty() {
        return uid;
    }
    jwt_user_id(jwt)
}

fn is_encrypted_value(raw: &str) -> bool {
    raw.trim()
        .get(..4)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("enc:"))
}

fn clean_plain_token(raw: &str) -> String {
    let token = account::strip_bearer(raw);
    if is_encrypted_value(&token) {
        String::new()
    } else {
        token
    }
}

fn raw_oauth_access(secret: &Value) -> String {
    account::strip_bearer(&text(
        secret,
        &["oauthAccessToken", "oauth_access_token", "bizToken", "biz_token"],
    ))
}

fn available_at(secret: &Value, now_ms: i64) -> (bool, &'static str) {
    let jwt = account::jwt(secret);
    if is_encrypted_value(&jwt) {
        return (
            false,
            "该账号的 ZCode 登录令牌仍为加密格式，请重新网页登录或导入明文凭证",
        );
    }
    if jwt.is_empty() {
        return (
            false,
            "该账号缺少 ZCode 登录令牌（JWT），请通过网页登录或导入完整凭证",
        );
    }
    if account::token_expired_at(&jwt, now_ms, ZCODE_JWT_CLOCK_SKEW_MS) {
        return (false, "该账号的 ZCode 登录态已过期，请重新网页登录");
    }
    if resolve_user_id(secret, &jwt).is_empty() {
        return (
            false,
            "该账号缺少用户 ID，无法准备客户端身份，请重新网页登录",
        );
    }
    let raw_oauth = raw_oauth_access(secret);
    if is_encrypted_value(&raw_oauth) {
        return (
            false,
            "该账号的 Z.AI 登录令牌仍为加密格式，请重新网页登录或导入明文凭证",
        );
    }
    let oauth_access = clean_plain_token(&raw_oauth);
    if oauth_access.is_empty() {
        return (
            false,
            "该账号缺少 Z.AI OAuth 业务令牌，无法切换到 ZCode 客户端，请重新网页登录或导入完整凭证",
        );
    }
    if account::token_expired_at(&oauth_access, now_ms, ZCODE_JWT_CLOCK_SKEW_MS) {
        return (false, "该账号的 Z.AI 业务登录态已过期，请重新网页登录");
    }
    (true, "")
}

fn available(secret: &Value) -> (bool, &'static str) {
    available_at(secret, sdk::now())
}

pub fn is_available(secret: &Value) -> bool {
    available(secret).0
}

pub fn check() -> Result<Value> {
    let context = launch::context()?;
    if context["client"].as_str() != Some("zcode") {
        return Err(Error::unsupported());
    }
    let record = account::record()?;
    let (ok, reason) = available(&record["secret"]);
    Ok(launch::ready(ok, reason))
}

fn patch_builtin_provider(
    providers: &mut serde_json::Map<String, Value>,
    id: &str,
    default_name: &str,
    base_url: &str,
    api_key: &str,
) {
    let key = api_key.trim();
    let mut entry = providers
        .get(id)
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    if !entry.get("name").is_some_and(Value::is_string) {
        entry.insert("name".into(), json!(default_name));
    }
    entry.insert("kind".into(), json!("anthropic"));
    entry.insert("source".into(), json!("custom"));
    let mut options = entry
        .get("options")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    options.insert("apiKey".into(), json!(key));
    options.insert("baseURL".into(), json!(base_url));
    if key.is_empty() {
        options.insert("apiKeyRequired".into(), json!(true));
        entry.insert("enabled".into(), json!(false));
    } else {
        options.remove("apiKeyRequired");
        entry.insert("enabled".into(), json!(true));
        entry.remove("systemDisabledReason");
    }
    entry.insert("options".into(), Value::Object(options));
    providers.insert(id.into(), Value::Object(entry));
}

fn deactivate_family_builtins(providers: &mut serde_json::Map<String, Value>, inactive: &str) {
    let prefix = format!("builtin:{inactive}");
    for (id, value) in providers.iter_mut() {
        if (id == &prefix || id.starts_with(&format!("{prefix}-"))) && value.is_object() {
            if let Some(obj) = value.as_object_mut() {
                obj.insert("enabled".into(), json!(false));
                obj.insert("systemDisabledReason".into(), json!("oauth_provider_inactive"));
            }
        }
    }
}

fn encode_uri_component(input: &str) -> String {
    let mut out = String::with_capacity(input.len() * 2);
    for byte in input.bytes() {
        if byte.is_ascii_alphanumeric()
            || matches!(byte, b'-' | b'_' | b'.' | b'!' | b'~' | b'*' | b'\'' | b'(' | b')')
        {
            out.push(byte as char);
        } else {
            use std::fmt::Write;
            let _ = write!(&mut out, "%{byte:02X}");
        }
    }
    out
}

fn project_key_location_entry(secret: &Value, account_id: &str) -> Option<(String, String)> {
    let org_id = text(secret, &["codingKeyOrgId"]);
    let project_id = text(secret, &["codingKeyProjectId"]);
    let key_id = text(secret, &["codingKeyId"]);
    if account_id.is_empty() || org_id.is_empty() || project_id.is_empty() || key_id.is_empty() {
        return None;
    }
    let key_tuple = json!([
        ZAI_API_ORIGIN,
        FAMILY,
        account_id,
        Value::Null,
        1,
        "non-team"
    ])
    .to_string();
    let key = format!("project-key-location:v1:{}", encode_uri_component(&key_tuple));
    let value = json!({
        "organizationId": org_id,
        "projectId": project_id,
        "apiKeyId": key_id,
    })
    .to_string();
    Some((key, value))
}

fn build_changes(
    secret: &Value,
    prev_config: &Value,
    prev_settings: &Value,
    session_revision: &str,
    now_ms: i64,
) -> Vec<Change> {
    let jwt = account::jwt(secret);
    let uid = resolve_user_id(secret, &jwt);
    let raw_access = clean_plain_token(&account::access(secret));
    let pat_still_expired = account::is_pat(secret)
        && account::pat_expires_at(secret).is_some_and(|exp| exp <= now_ms);
    let coding_key = if !raw_access.is_empty() && raw_access != jwt && !pat_still_expired {
        raw_access.as_str()
    } else {
        ""
    };
    let oauth_access = clean_plain_token(&raw_oauth_access(secret));
    let oauth_refresh = clean_plain_token(&text(
        secret,
        &[
            "oauthRefreshToken",
            "oauth_refresh_token",
            "refreshToken",
            "refresh_token",
        ],
    ));
    let email = text(secret, &["email"]);
    let raw_name = text(secret, &["name"]);
    let display_name = if !raw_name.is_empty() {
        raw_name
    } else if !email.is_empty() {
        email.clone()
    } else {
        uid.clone()
    };
    let user_info = json!({
        "id": uid,
        "user_id": uid,
        "username": display_name,
        "displayName": display_name,
        "name": display_name,
        "email": email,
        "rawProfile": {
            "user_id": uid,
            "name": display_name,
            "email": email,
            "zcodeProfileSchemaVersion": 2
        }
    })
    .to_string();

    let mut creds_map = serde_json::Map::new();
    creds_map.insert("zcodejwttoken".into(), json!(jwt));
    creds_map.insert("oauth:active_provider".into(), json!(FAMILY));
    creds_map.insert("oauth:session_revision".into(), json!(session_revision));
    creds_map.insert("oauth:linked_bigmodel".into(), Value::Null);
    creds_map.insert("oauth:login_attribution".into(), Value::Null);
    creds_map.insert(format!("oauth:{FAMILY}:access_token"), json!(oauth_access));
    creds_map.insert(
        format!("oauth:{FAMILY}:refresh_token"),
        if oauth_refresh.is_empty() {
            Value::Null
        } else {
            json!(oauth_refresh)
        },
    );
    creds_map.insert(format!("oauth:{FAMILY}:user_info"), json!(user_info));
    creds_map.insert(format!("oauth:{INACTIVE_FAMILY}:access_token"), Value::Null);
    creds_map.insert(format!("oauth:{INACTIVE_FAMILY}:refresh_token"), Value::Null);
    creds_map.insert(format!("oauth:{INACTIVE_FAMILY}:user_info"), Value::Null);
    creds_map.insert("oauth:zai_cn:access_token".into(), Value::Null);
    creds_map.insert("oauth:zai_cn:refresh_token".into(), Value::Null);
    creds_map.insert("oauth:zai_cn:user_info".into(), Value::Null);
    if !coding_key.is_empty() {
        creds_map.insert(
            format!("account-provider:coding-plan:account:{FAMILY}-individual-coding-plan:account:{uid}:api-key"),
            json!(coding_key),
        );
    }
    if let Some((loc_key, loc_value)) = project_key_location_entry(secret, &uid) {
        creds_map.insert(loc_key, json!(loc_value));
    }

    let mut providers = prev_config
        .get("provider")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    patch_builtin_provider(
        &mut providers,
        "builtin:zai",
        "Z.ai - API Key",
        ZAI_ANTHROPIC_BASE,
        "",
    );
    patch_builtin_provider(
        &mut providers,
        "builtin:zai-coding-plan",
        "Z.ai - Coding Plan",
        ZAI_ANTHROPIC_BASE,
        coding_key,
    );
    patch_builtin_provider(
        &mut providers,
        "builtin:zai-start-plan",
        "Z.ai - Coding Plan",
        START_PLAN_ANTHROPIC_BASE,
        &jwt,
    );
    deactivate_family_builtins(&mut providers, INACTIVE_FAMILY);
    let config_value = json!({ "provider": Value::Object(providers) });

    let use_start = account::plan(secret) == account::START;
    let selection_kind = if use_start {
        "start-plan"
    } else {
        "individual-coding-plan"
    };
    let mut selections = prev_settings
        .get("providerFamilyConnectionSelections")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    selections.insert(FAMILY.into(), json!({ "kind": selection_kind }));
    let mut modes = prev_settings
        .get("modelProviderFamilyModes")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    modes.insert(FAMILY.into(), json!("oauth"));
    let selected_keys_value = prev_settings
        .get("modelProviderFamilySelectedKeys")
        .and_then(Value::as_object)
        .cloned()
        .map(|mut keys| {
            let suffix = if use_start { "start-plan" } else { "coding-plan" };
            keys.insert(
                FAMILY.into(),
                json!(format!("coding-plan:builtin:{FAMILY}-{suffix}")),
            );
            Value::Object(keys)
        })
        .unwrap_or(Value::Null);
    let prev_updated_at = prev_settings
        .get("providerFamilyDomainUpdatedAt")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let domain_updated_at = now_ms.max(prev_updated_at.saturating_add(1));
    let settings_value = json!({
        "providerFamilyDomain": FAMILY,
        "providerFamilyDomainUpdatedAt": domain_updated_at,
        "providerFamilyDomainMigrated": true,
        "providerFamilyConnectionSelections": Value::Object(selections),
        "modelProviderFamilyModes": Value::Object(modes),
        "modelProviderFamilySelectedKeys": selected_keys_value
    });

    vec![
        Change {
            resource: "credentials".into(),
            value: Value::Object(creds_map),
        },
        Change {
            resource: "config".into(),
            value: config_value,
        },
        Change {
            resource: "settings".into(),
            value: settings_value,
        },
    ]
}

pub fn prepare() -> Result<Value> {
    let context = launch::context()?;
    let client = context["client"].as_str().ok_or_else(Error::unsupported)?;
    if client != "zcode" || context["preparing"] != true {
        return Err(Error::unsupported());
    }
    let mut raw = sdk::account()?;
    let mut secret = account::decode(&raw["secret"])?;
    let (ok, reason) = available(&secret);
    if !ok {
        return Err(Error::http(409, reason));
    }
    if account::pat_location(&secret).is_some()
        && account::pat_expiring(&secret, account::PAT_RENEW_LEAD_MS)
    {
        match account::refresh_pat_for_coding(false) {
            Ok(_) => {
                raw = sdk::account()?;
                secret = account::decode(&raw["secret"])?;
            }
            Err(error) if error.code.as_deref() == Some("forbidden") => return Err(error),
            Err(error)
                if error.code.as_deref() == Some("refresh_token_expired")
                    || error.status == Some(401) =>
            {
                return Err(Error::http(
                    409,
                    "该账号的 Z.AI 业务登录态已在服务端失效，请重新网页登录",
                ));
            }
            Err(_) => {
                // 临时网络故障不阻断切号，ZCode 4.x 运行时会通过有效业务令牌按需签发 PAT。
            }
        }
    }
    let (ok, reason) = available(&secret);
    if !ok {
        return Err(Error::http(409, reason));
    }

    let _prev_creds = launch::existing("credentials")?;
    let prev_config = launch::existing("config")?;
    let prev_settings = launch::existing("settings")?;
    let session_revision = network::uuid()?;
    let changes = build_changes(
        &secret,
        &prev_config,
        &prev_settings,
        &session_revision,
        sdk::now(),
    );

    if sdk::account()?["secret"] != raw["secret"] {
        return Err(Error::http(409, "ZCode 国际版账号已变化，请重新操作"));
    }
    launch::plan(client, raw["secret"].clone(), changes)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_jwt(user_id: &str, exp_secs: i64) -> String {
        let header = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(r#"{"alg":"HS256","typ":"JWT"}"#);
        let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(json!({ "user_id": user_id, "exp": exp_secs }).to_string());
        format!("{header}.{payload}.sig")
    }

    #[test]
    fn intl_availability_checks_oauth_presence_and_clock_skew() {
        let now_ms = 1_800_000_000_000_i64;
        let valid_exp = (now_ms / 1000) + 3600;
        let jwt = make_jwt("u-intl-1", valid_exp);
        let oauth = make_jwt("u-intl-1", valid_exp + 120);

        let missing = json!({ "jwt": jwt, "userId": "u-intl-1" });
        assert!(!available_at(&missing, now_ms).0);

        let skew_oauth = make_jwt("u-intl-1", (now_ms / 1000) + 10);
        let expiring = json!({ "jwt": jwt, "oauthAccessToken": skew_oauth, "userId": "u-intl-1" });
        assert!(!available_at(&expiring, now_ms).0);

        let valid = json!({ "jwt": jwt, "oauthAccessToken": oauth, "userId": "u-intl-1" });
        assert!(available_at(&valid, now_ms).0);
    }

    #[test]
    fn intl_build_changes_clears_cn_and_linked_keys_and_writes_pat_location() {
        let now_ms = 1_800_000_000_000_i64;
        let valid_exp = (now_ms / 1000) + 3600;
        let jwt = make_jwt("u-intl-2", valid_exp);
        let oauth = make_jwt("u-intl-2", valid_exp + 300);
        let secret = json!({
            "jwt": jwt,
            "oauthAccessToken": oauth,
            "accessToken": "fresh-intl-pat",
            "codingKeyMode": account::PAT_MODE,
            "codingKeyOrgId": "org-intl",
            "codingKeyProjectId": "proj-intl",
            "codingKeyId": "key-intl",
            "codingPatExpiresAt": now_ms + 600_000,
            "userId": "u-intl-2",
            "name": "Intl Tester",
            "email": "intl@example.com",
            "zcodePlan": account::CODING
        });

        let changes = build_changes(&secret, &json!({}), &json!({}), "rev-intl-1", now_ms);
        let creds = &changes[0].value;
        assert_eq!(creds["oauth:active_provider"], "zai");
        assert_eq!(creds["oauth:session_revision"], "rev-intl-1");
        assert_eq!(creds["oauth:login_attribution"], Value::Null);
        assert_eq!(creds["oauth:linked_bigmodel"], Value::Null);
        assert_eq!(creds["oauth:zai_cn:access_token"], Value::Null);
        assert_eq!(creds["oauth:zai_cn:refresh_token"], Value::Null);
        assert_eq!(creds["oauth:zai_cn:user_info"], Value::Null);
        assert_eq!(creds["oauth:bigmodel:access_token"], Value::Null);
        assert_eq!(creds["oauth:zai:access_token"], oauth);

        let (loc_key, _) = project_key_location_entry(&secret, "u-intl-2").unwrap();
        assert!(creds.get(&loc_key).is_some());
        let imported = super::super::import_credentials::extract(creds, "").unwrap();
        assert_eq!(
            imported.pat_location,
            Some(("org-intl".into(), "proj-intl".into(), "key-intl".into()))
        );

        let settings = &changes[2].value;
        assert_eq!(settings["providerFamilyDomain"], "zai");
        assert_eq!(settings["providerFamilyDomainMigrated"], true);
        assert_eq!(settings["modelProviderFamilyModes"]["zai"], "oauth");
    }
}
