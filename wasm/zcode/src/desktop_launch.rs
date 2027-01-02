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

const FAMILY: &str = "bigmodel";
const ZAI_CN_PROVIDER: &str = "zai_cn";
const INACTIVE_FAMILY: &str = "zai";
const BIGMODEL_API_ORIGIN: &str = "https://bigmodel.cn";
const BIGMODEL_ANTHROPIC_BASE: &str = "https://open.bigmodel.cn/api/anthropic";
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

fn raw_zai_cn_access(secret: &Value) -> String {
    account::strip_bearer(&text(
        secret,
        &["zaiCnAccessToken", "zai_cn_access_token"],
    ))
}

fn resolved_bigmodel_oauth(secret: &Value, jwt: &str) -> String {
    let token = clean_plain_token(&raw_oauth_access(secret));
    // BigModel 业务令牌绝不能与 ZCode 共享 JWT 混用；旧版误回填会导致 ZCode 启动即 401 退登。
    if token.is_empty() || token == jwt {
        String::new()
    } else {
        token
    }
}

fn resolved_zai_cn_oauth(secret: &Value) -> String {
    clean_plain_token(&raw_zai_cn_access(secret))
}

fn active_channel(secret: &Value, jwt: &str) -> &'static str {
    let zai_cn = resolved_zai_cn_oauth(secret);
    if zai_cn.is_empty() {
        return FAMILY;
    }
    let provider = text(secret, &["oauthProvider", "oauth_provider"]);
    if provider.eq_ignore_ascii_case(ZAI_CN_PROVIDER)
        || resolved_bigmodel_oauth(secret, jwt).is_empty()
    {
        ZAI_CN_PROVIDER
    } else {
        FAMILY
    }
}

fn available_at(secret: &Value, now_ms: i64) -> (bool, &'static str) {
    let raw_jwt = account::jwt(secret);
    if is_encrypted_value(&raw_jwt) {
        return (
            false,
            "该账号的 ZCode 登录令牌仍为加密格式，请重新网页登录或导入明文凭证",
        );
    }
    if raw_jwt.is_empty() {
        return (
            false,
            "该账号缺少 ZCode 登录令牌（JWT），请通过网页登录或导入完整凭证",
        );
    }
    if account::token_expired_at(&raw_jwt, now_ms, ZCODE_JWT_CLOCK_SKEW_MS) {
        return (false, "该账号的 ZCode 登录态已过期，请重新网页登录");
    }
    if resolve_user_id(secret, &raw_jwt).is_empty() {
        return (
            false,
            "该账号缺少用户 ID，无法准备客户端身份，请重新网页登录",
        );
    }
    if active_channel(secret, &raw_jwt) == ZAI_CN_PROVIDER {
        return (true, "");
    }
    let raw_oauth = raw_oauth_access(secret);
    if is_encrypted_value(&raw_oauth) {
        return (
            false,
            "该账号的 BigModel 登录令牌仍为加密格式，请重新网页登录或导入明文凭证",
        );
    }
    let oauth_access = resolved_bigmodel_oauth(secret, &raw_jwt);
    if oauth_access.is_empty() {
        return (
            false,
            "该账号缺少 BigModel OAuth 登录令牌，无法切换到 ZCode 客户端，请重新网页登录或导入完整凭证",
        );
    }
    if account::token_expired_at(&oauth_access, now_ms, ZCODE_JWT_CLOCK_SKEW_MS) {
        return (false, "该账号的 BigModel 业务登录态已过期，请重新网页登录");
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

/// 与 JavaScript `encodeURIComponent` 对齐，构造 ZCode `project-key-location:v1:` 键名。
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
        BIGMODEL_API_ORIGIN,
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
    linked_bigmodel_revoked: bool,
) -> Vec<Change> {
    let jwt = account::jwt(secret);
    let uid = resolve_user_id(secret, &jwt);
    let channel = active_channel(secret, &jwt);
    let oauth_access = resolved_bigmodel_oauth(secret, &jwt);
    let oauth_refresh = clean_plain_token(&text(
        secret,
        &[
            "oauthRefreshToken",
            "oauth_refresh_token",
            "refreshToken",
            "refresh_token",
        ],
    ));
    let zai_cn_access = resolved_zai_cn_oauth(secret);
    let zai_cn_refresh = clean_plain_token(&text(
        secret,
        &["zaiCnRefreshToken", "zai_cn_refresh_token"],
    ));
    let bm_customer_id = {
        let explicit = text(secret, &["bigmodelCustomerId", "bigmodel_customer_id"]);
        if explicit.is_empty() {
            uid.clone()
        } else {
            explicit
        }
    };
    let raw_access = clean_plain_token(&account::access(secret));
    let pat_still_expired = account::is_pat(secret)
        && account::pat_expires_at(secret).is_some_and(|exp| exp <= now_ms);
    let coding_key = if !raw_access.is_empty()
        && raw_access != jwt
        && !linked_bigmodel_revoked
        && !pat_still_expired
    {
        raw_access.as_str()
    } else {
        ""
    };

    let email = text(secret, &["email"]);
    let raw_name = text(secret, &["name"]);
    let display_name = if !raw_name.is_empty() {
        raw_name
    } else if !email.is_empty() {
        email.clone()
    } else {
        uid.clone()
    };

    let mut creds_map = serde_json::Map::new();
    creds_map.insert("zcodejwttoken".into(), json!(jwt));
    creds_map.insert("oauth:active_provider".into(), json!(channel));
    creds_map.insert("oauth:session_revision".into(), json!(session_revision));
    // 不跨账号透传上一账号的渠道归因（且可能是本机密文）；恢复原凭证时会由备份原样还原。
    creds_map.insert("oauth:login_attribution".into(), Value::Null);
    creds_map.insert(format!("oauth:{INACTIVE_FAMILY}:access_token"), Value::Null);
    creds_map.insert(format!("oauth:{INACTIVE_FAMILY}:refresh_token"), Value::Null);
    creds_map.insert(format!("oauth:{INACTIVE_FAMILY}:user_info"), Value::Null);

    let mut has_bigmodel_material = false;
    if channel == ZAI_CN_PROVIDER {
        let zai_cn_user_info = json!({
            "id": uid,
            "user_id": uid,
            "username": display_name,
            "displayName": display_name,
            "name": display_name,
            "email": email,
            "rawProfile": {
                "user_id": uid,
                "name": display_name,
                "email": email
            }
        })
        .to_string();
        creds_map.insert("oauth:zai_cn:access_token".into(), json!(zai_cn_access));
        creds_map.insert(
            "oauth:zai_cn:refresh_token".into(),
            if zai_cn_refresh.is_empty() {
                Value::Null
            } else {
                json!(zai_cn_refresh)
            },
        );
        creds_map.insert("oauth:zai_cn:user_info".into(), json!(zai_cn_user_info));
        creds_map.insert("oauth:bigmodel:access_token".into(), Value::Null);
        creds_map.insert("oauth:bigmodel:refresh_token".into(), Value::Null);
        creds_map.insert("oauth:bigmodel:user_info".into(), Value::Null);
        let linked_valid = !linked_bigmodel_revoked
            && !oauth_access.is_empty()
            && !account::token_expired_at(&oauth_access, now_ms, ZCODE_JWT_CLOCK_SKEW_MS);
        if linked_valid {
            has_bigmodel_material = true;
            creds_map.insert(
                "oauth:linked_bigmodel".into(),
                json!(json!({
                    "userId": uid,
                    "customerId": bm_customer_id,
                    "accessToken": oauth_access,
                })
                .to_string()),
            );
        } else {
            creds_map.insert("oauth:linked_bigmodel".into(), Value::Null);
        }
    } else {
        has_bigmodel_material = true;
        let user_info = json!({
            "id": uid,
            "username": display_name,
            "displayName": display_name,
            "email": email,
            "rawProfile": {
                "user_id": uid,
                "name": display_name,
                "email": email,
                "zcodeProfileSchemaVersion": 2
            }
        })
        .to_string();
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
        creds_map.insert("oauth:linked_bigmodel".into(), Value::Null);
        creds_map.insert("oauth:zai_cn:access_token".into(), Value::Null);
        creds_map.insert("oauth:zai_cn:refresh_token".into(), Value::Null);
        creds_map.insert("oauth:zai_cn:user_info".into(), Value::Null);
    }

    if !coding_key.is_empty() {
        creds_map.insert(
            format!("account-provider:coding-plan:account:{FAMILY}-individual-coding-plan:account:{uid}:api-key"),
            json!(coding_key),
        );
    }
    if has_bigmodel_material {
        if let Some((loc_key, loc_value)) = project_key_location_entry(secret, &bm_customer_id) {
            creds_map.insert(loc_key, json!(loc_value));
        }
    }

    let mut providers = prev_config
        .get("provider")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    patch_builtin_provider(
        &mut providers,
        "builtin:bigmodel",
        "Bigmodel - API Key",
        BIGMODEL_ANTHROPIC_BASE,
        coding_key,
    );
    patch_builtin_provider(
        &mut providers,
        "builtin:bigmodel-coding-plan",
        "BigModel - Coding Plan",
        BIGMODEL_ANTHROPIC_BASE,
        coding_key,
    );
    patch_builtin_provider(
        &mut providers,
        "builtin:bigmodel-start-plan",
        "BigModel- Coding Plan",
        START_PLAN_ANTHROPIC_BASE,
        &jwt,
    );
    deactivate_family_builtins(&mut providers, INACTIVE_FAMILY);
    let config_value = json!({ "provider": Value::Object(providers) });

    let use_start = account::plan(secret) == account::START
        || (coding_key.is_empty() && !has_bigmodel_material);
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
    let initial_jwt = account::jwt(&secret);
    let channel = active_channel(&secret, &initial_jwt);
    let mut linked_bigmodel_revoked = false;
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
                if channel == FAMILY {
                    return Err(Error::http(
                        409,
                        "该账号的 BigModel 业务登录态已在服务端失效，请重新网页登录",
                    ));
                }
                linked_bigmodel_revoked = true;
            }
            Err(_) => {
                // 临时网络或 5xx 故障不阻断切号；ZCode 4.x 会使用有效 OAuth 令牌现场签发 PAT。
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
        linked_bigmodel_revoked,
    );

    if sdk::account()?["secret"] != raw["secret"] {
        return Err(Error::http(409, "ZCode 账号或凭据已变化，请重试当前操作"));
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
    fn bigmodel_availability_requires_distinct_non_expired_oauth_token() {
        let now_ms = 1_800_000_000_000_i64;
        let valid_exp = (now_ms / 1000) + 3600;
        let skew_exp = (now_ms / 1000) + 15;
        let jwt = make_jwt("u-1", valid_exp);
        let oauth = make_jwt("u-1", valid_exp + 60);

        // 缺失 oauthAccessToken 时拒绝切号，绝不再拿 jwt 兜底。
        let missing_oauth = json!({ "jwt": jwt, "userId": "u-1" });
        assert!(!available_at(&missing_oauth, now_ms).0);

        // oauthAccessToken 误填为 jwt 时同样拒绝。
        let same_as_jwt = json!({ "jwt": jwt, "oauthAccessToken": jwt, "userId": "u-1" });
        assert!(!available_at(&same_as_jwt, now_ms).0);

        // oauthAccessToken 落在 30 秒 clock skew 内即视为过期。
        let skew_oauth = make_jwt("u-1", skew_exp);
        let expiring_oauth = json!({ "jwt": jwt, "oauthAccessToken": skew_oauth, "userId": "u-1" });
        assert!(!available_at(&expiring_oauth, now_ms).0);

        // 密文 enc: 不允许通过。
        let enc_oauth = json!({ "jwt": jwt, "oauthAccessToken": "enc:v2:os:0123456789abcdef01234567:a.b.c", "userId": "u-1" });
        assert!(!available_at(&enc_oauth, now_ms).0);

        // 有效 jwt + 独立有效 oauthAccessToken 通过。
        let valid = json!({ "jwt": jwt, "oauthAccessToken": oauth, "userId": "u-1" });
        assert!(available_at(&valid, now_ms).0);
    }

    #[test]
    fn zai_cn_channel_writes_unified_keys_linked_bigmodel_and_bigmodel_family_domain() {
        let now_ms = 1_800_000_000_000_i64;
        let valid_exp = (now_ms / 1000) + 3600;
        let jwt = make_jwt("u-cn-1", valid_exp);
        let bm_oauth = make_jwt("bm-cust-9", valid_exp + 120);
        let secret = json!({
            "jwt": jwt,
            "oauthProvider": "zai_cn",
            "zaiCnAccessToken": "cn-upstream-oauth-token",
            "oauthAccessToken": bm_oauth,
            "bigmodelCustomerId": "bm-cust-9",
            "accessToken": "fresh-pat-token",
            "codingKeyMode": account::PAT_MODE,
            "codingKeyOrgId": "org-1",
            "codingKeyProjectId": "proj-1",
            "codingKeyId": "key-1",
            "codingPatExpiresAt": now_ms + 600_000,
            "userId": "u-cn-1",
            "name": "CN Tester",
            "email": "cn@example.com",
            "zcodePlan": account::CODING
        });

        assert!(available_at(&secret, now_ms).0);
        let prev_settings = json!({
            "providerFamilyDomain": "zai",
            "providerFamilyDomainUpdatedAt": now_ms + 500,
            "modelProviderFamilyModes": { "zai": "oauth" }
        });
        let changes = build_changes(&secret, &json!({}), &prev_settings, "rev-uuid-1", now_ms, false);
        let creds = &changes[0].value;
        assert_eq!(creds["oauth:active_provider"], "zai_cn");
        assert_eq!(creds["oauth:session_revision"], "rev-uuid-1");
        assert_eq!(creds["oauth:login_attribution"], Value::Null);
        assert_eq!(creds["oauth:zai_cn:access_token"], "cn-upstream-oauth-token");
        assert_eq!(creds["oauth:bigmodel:access_token"], Value::Null);
        assert_eq!(creds["oauth:zai:access_token"], Value::Null);

        let linked: Value = serde_json::from_str(creds["oauth:linked_bigmodel"].as_str().unwrap()).unwrap();
        assert_eq!(linked["userId"], "u-cn-1");
        assert_eq!(linked["customerId"], "bm-cust-9");
        assert_eq!(linked["accessToken"], bm_oauth);

        let (expected_loc_key, _) = project_key_location_entry(&secret, "bm-cust-9").unwrap();
        assert!(expected_loc_key.starts_with("project-key-location:v1:"));
        let loc_val: Value = serde_json::from_str(creds[&expected_loc_key].as_str().unwrap()).unwrap();
        assert_eq!(loc_val, json!({ "organizationId": "org-1", "projectId": "proj-1", "apiKeyId": "key-1" }));

        // 验证生成的 project-key-location 键能被本插件 import_credentials 无损反解。
        let imported = super::super::import_credentials::extract(creds, "").unwrap();
        assert_eq!(imported.oauth_provider, "zai_cn");
        assert_eq!(imported.zai_cn_access, "cn-upstream-oauth-token");
        assert_eq!(imported.bigmodel_customer_id, "bm-cust-9");
        assert_eq!(
            imported.pat_location,
            Some(("org-1".into(), "proj-1".into(), "key-1".into()))
        );

        let settings = &changes[2].value;
        assert_eq!(settings["providerFamilyDomain"], "bigmodel");
        assert_eq!(settings["providerFamilyDomainUpdatedAt"], now_ms + 501);
        assert_eq!(settings["providerFamilyDomainMigrated"], true);
        assert_eq!(settings["modelProviderFamilyModes"]["bigmodel"], "oauth");
    }

    #[test]
    fn bigmodel_channel_clears_stale_zai_cn_and_linked_keys_and_writes_pat_location() {
        let now_ms = 1_800_000_000_000_i64;
        let valid_exp = (now_ms / 1000) + 3600;
        let jwt = make_jwt("u-bm-2", valid_exp);
        let oauth = make_jwt("u-bm-2", valid_exp + 300);
        let secret = json!({
            "jwt": jwt,
            "oauthAccessToken": oauth,
            "oauthRefreshToken": "rt-2",
            "accessToken": "expired-pat",
            "codingKeyMode": account::PAT_MODE,
            "codingKeyOrgId": "org-2",
            "codingKeyProjectId": "proj-2",
            "codingKeyId": "key-2",
            "codingPatExpiresAt": now_ms - 10_000,
            "userId": "u-bm-2",
            "name": "BM Tester",
            "zcodePlan": account::CODING
        });

        let changes = build_changes(&secret, &json!({}), &json!({}), "rev-uuid-2", now_ms, false);
        let creds = &changes[0].value;
        assert_eq!(creds["oauth:active_provider"], "bigmodel");
        assert_eq!(creds["oauth:session_revision"], "rev-uuid-2");
        assert_eq!(creds["oauth:login_attribution"], Value::Null);
        assert_eq!(creds["oauth:linked_bigmodel"], Value::Null);
        assert_eq!(creds["oauth:zai_cn:access_token"], Value::Null);
        assert_eq!(creds["oauth:zai_cn:refresh_token"], Value::Null);
        assert_eq!(creds["oauth:zai_cn:user_info"], Value::Null);
        assert_eq!(creds["oauth:bigmodel:access_token"], oauth);
        assert_eq!(creds["oauth:bigmodel:refresh_token"], "rt-2");
        // 已过期 PAT 不应写进旧版 account-provider key，避免污染 3.x 回退路径。
        assert!(creds
            .as_object()
            .unwrap()
            .keys()
            .all(|k| !k.starts_with("account-provider:")));
        // 但 PAT 位置键仍应写回，方便 ZCode 4.x 直接签发新 PAT。
        let (loc_key, _) = project_key_location_entry(&secret, "u-bm-2").unwrap();
        assert!(creds.get(&loc_key).is_some());
        // 且具备 BigModel 业务材料时仍保持 individual-coding-plan 选择，不降级成 start-plan。
        assert_eq!(
            changes[2].value["providerFamilyConnectionSelections"]["bigmodel"]["kind"],
            "individual-coding-plan"
        );
    }

    #[test]
    fn zai_cn_omits_expired_linked_bigmodel_so_zcode_can_refresh_via_profile() {
        let now_ms = 1_800_000_000_000_i64;
        let valid_exp = (now_ms / 1000) + 3600;
        let expired_exp = (now_ms / 1000) - 60;
        let jwt = make_jwt("u-cn-3", valid_exp);
        let expired_bm = make_jwt("u-cn-3", expired_exp);
        let secret = json!({
            "jwt": jwt,
            "oauthProvider": "zai_cn",
            "zaiCnAccessToken": "cn-token-3",
            "oauthAccessToken": expired_bm,
            "userId": "u-cn-3"
        });
        assert!(available_at(&secret, now_ms).0);
        let changes = build_changes(&secret, &json!({}), &json!({}), "rev-uuid-3", now_ms, false);
        assert_eq!(changes[0].value["oauth:active_provider"], "zai_cn");
        assert_eq!(changes[0].value["oauth:linked_bigmodel"], Value::Null);
    }
}
