//! 兼容导入 ZCode 国内版原生凭据（`credentials.json` / `config.json`）及 `zcode-switch` 账号快照。
//! 只处理明文 JSON；本机 `enc:v1` 密文由宿主在导入入口预先解密，未解密的密文绝不当作有效令牌放行。
use super::{
    account::{self, strip_bearer, CODING, START},
    network::text,
};
use agent2api_wasm_sdk::{Error, Result, Value};

const FAMILY: &str = "bigmodel";
const OTHER_FAMILY: &str = "zai";

pub struct Extracted {
    pub access: String,
    pub jwt: String,
    pub oauth_provider: String,
    pub oauth_access: String,
    pub oauth_refresh: String,
    pub zai_cn_access: String,
    pub zai_cn_refresh: String,
    pub bigmodel_customer_id: String,
    pub user_id: String,
    pub name: String,
    pub email: String,
    pub explicit_mid: String,
    pub virtual_mid: String,
    pub explicit_plan: String,
    pub config_prefers_start: bool,
    pub saw_encrypted: bool,
    pub pat_location: Option<(String, String, String)>,
    pub pat_mode: bool,
    pub pat_expires_at: Option<i64>,
}

fn clean_secret(raw: &str, saw_encrypted: &mut bool) -> String {
    let token = strip_bearer(raw);
    if token
        .get(..4)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("enc:"))
    {
        *saw_encrypted = true;
        return String::new();
    }
    token
}

fn clean_plain(raw: &str, saw_encrypted: &mut bool) -> String {
    let trimmed = raw.trim();
    if trimmed
        .get(..4)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("enc:"))
    {
        *saw_encrypted = true;
        return String::new();
    }
    trimmed.to_string()
}

fn first_secret(sources: &[&Value], keys: &[&str], saw_encrypted: &mut bool) -> String {
    for source in sources {
        if !source.is_object() {
            continue;
        }
        for key in keys {
            if let Some(raw) = source.get(*key).and_then(Value::as_str) {
                let value = clean_secret(raw, saw_encrypted);
                if !value.is_empty() {
                    return value;
                }
            }
        }
    }
    String::new()
}

fn first_text(sources: &[&Value], keys: &[&str], saw_encrypted: &mut bool) -> String {
    for source in sources {
        if !source.is_object() {
            continue;
        }
        for key in keys {
            if let Some(raw) = source.get(*key).and_then(Value::as_str) {
                let value = clean_plain(raw, saw_encrypted);
                if !value.is_empty() {
                    return value;
                }
            }
        }
    }
    String::new()
}

fn first_user_id(sources: &[&Value]) -> String {
    for source in sources {
        if !source.is_object() {
            continue;
        }
        let uid = account::user(source);
        if !uid.is_empty() {
            return uid;
        }
    }
    String::new()
}

fn parse_user_info(sources: &[&Value], key: &str, saw_encrypted: &mut bool) -> Option<Value> {
    for source in sources {
        let Some(item) = source.get(key) else {
            continue;
        };
        if item.is_object() {
            return Some(item.clone());
        }
        if let Some(raw) = item.as_str() {
            let plain = clean_plain(raw, saw_encrypted);
            if !plain.is_empty() {
                if let Ok(parsed) = serde_json::from_str::<Value>(&plain) {
                    if parsed.is_object() {
                        return Some(parsed);
                    }
                }
            }
        }
    }
    None
}

fn check_owner_fields(value: &Value) -> Result<()> {
    let prefix = text(value, &["idPrefix"]);
    if !prefix.is_empty() && prefix != "zcode-user-" {
        return Err(Error::http(400, "这份 ZCode 凭据不属于国内版"));
    }
    for key in ["provider", "providerId", "site", "region"] {
        let owner = text(value, &[key]);
        if !owner.is_empty()
            && !["zcode", FAMILY, "cn", "china", "domestic"].contains(&owner.as_str())
        {
            return Err(Error::http(
                400,
                "这份 ZCode 凭据属于国际版或其他提供商，请切换到对应提供商导入",
            ));
        }
    }
    Ok(())
}

fn has_family_signals(sources: &[&Value], providers: Option<&serde_json::Map<String, Value>>, family: &str) -> bool {
    let prefix = format!("oauth:{family}:");
    let builtin = format!("builtin:{family}");
    for source in sources {
        let Some(map) = source.as_object() else {
            continue;
        };
        for (key, value) in map {
            if key.starts_with(&prefix)
                && value
                    .as_str()
                    .is_some_and(|raw| !raw.trim().is_empty())
            {
                return true;
            }
            if family == FAMILY
                && (key.starts_with("oauth:zai_cn:") || key == "oauth:linked_bigmodel")
                && value
                    .as_str()
                    .is_some_and(|raw| !raw.trim().is_empty())
            {
                return true;
            }
            if key.starts_with("account-provider:")
                && key.ends_with(":api-key")
                && key.contains(family)
                && value
                    .as_str()
                    .is_some_and(|raw| !raw.trim().is_empty())
            {
                return true;
            }
        }
    }
    if let Some(map) = providers {
        for (id, entry) in map {
            if (id == &builtin || id.starts_with(&format!("{builtin}-")))
                && entry["options"]["apiKey"]
                    .as_str()
                    .is_some_and(|raw| !raw.trim().is_empty())
            {
                return true;
            }
        }
    }
    false
}

fn percent_decode(raw: &str) -> Option<String> {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut idx = 0;
    while idx < bytes.len() {
        if bytes[idx] == b'%' {
            if idx + 2 >= bytes.len() {
                return None;
            }
            let hi = (bytes[idx + 1] as char).to_digit(16)?;
            let lo = (bytes[idx + 2] as char).to_digit(16)?;
            out.push(((hi << 4) | lo) as u8);
            idx += 3;
        } else {
            out.push(bytes[idx]);
            idx += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn pat_location_from_creds(
    sources: &[&Value],
    saw_encrypted: &mut bool,
) -> Option<(String, String, String)> {
    const PREFIX: &str = "project-key-location:v1:";
    for source in sources {
        let Some(map) = source.as_object() else {
            continue;
        };
        let org = text(source, &["codingKeyOrgId"]);
        let project = text(source, &["codingKeyProjectId"]);
        let key = text(source, &["codingKeyId"]);
        if !org.is_empty() && !project.is_empty() && !key.is_empty() {
            return Some((org, project, key));
        }
        for (k, value) in map {
            let Some(rest) = k.strip_prefix(PREFIX) else {
                continue;
            };
            let Some(decoded) = percent_decode(rest) else {
                continue;
            };
            let Ok(parts) = serde_json::from_str::<Value>(&decoded) else {
                continue;
            };
            let Some(arr) = parts.as_array() else {
                continue;
            };
            if arr.len() < 5
                || arr[1].as_str() != Some(FAMILY)
                || !arr[3].is_null()
                || !(arr[4].as_i64() == Some(1) || arr[4].as_str() == Some("1"))
            {
                continue;
            }
            let loc = if value.is_object() {
                value.clone()
            } else if let Some(raw) = value.as_str() {
                let plain = clean_plain(raw, saw_encrypted);
                if plain.is_empty() {
                    continue;
                }
                match serde_json::from_str::<Value>(&plain) {
                    Ok(parsed) if parsed.is_object() => parsed,
                    _ => continue,
                }
            } else {
                continue;
            };
            let org = text(&loc, &["organizationId", "orgId", "id"]);
            let project = text(&loc, &["projectId"]);
            let key = text(&loc, &["apiKeyId", "apiKey"]);
            if !org.is_empty() && !project.is_empty() && !key.is_empty() {
                return Some((org, project, key));
            }
        }
    }
    None
}

fn coding_key_from_creds(sources: &[&Value], saw_encrypted: &mut bool) -> String {
    for source in sources {
        let Some(map) = source.as_object() else {
            continue;
        };
        for (key, value) in map {
            if !key.starts_with("account-provider:")
                || !key.ends_with(":api-key")
                || !key.contains("coding-plan")
            {
                continue;
            }
            if key.contains(OTHER_FAMILY) && !key.contains(FAMILY) {
                continue;
            }
            if let Some(raw) = value.as_str() {
                let token = clean_secret(raw, saw_encrypted);
                if !token.is_empty() {
                    return token;
                }
            }
        }
    }
    String::new()
}

fn config_providers<'a>(
    root: &'a Value,
    inner: Option<&'a Value>,
) -> Option<&'a serde_json::Map<String, Value>> {
    for candidate in [
        root.get("config").and_then(|v| v.get("provider")),
        inner.and_then(|v| v.get("config")).and_then(|v| v.get("provider")),
        root.get("provider"),
        inner.and_then(|v| v.get("provider")),
    ] {
        if let Some(map) = candidate.and_then(Value::as_object) {
            return Some(map);
        }
    }
    None
}

fn provider_api_key(
    providers: Option<&serde_json::Map<String, Value>>,
    ids: &[&str],
    saw_encrypted: &mut bool,
) -> String {
    let Some(map) = providers else {
        return String::new();
    };
    for id in ids {
        if let Some(raw) = map
            .get(*id)
            .and_then(|entry| entry.get("options"))
            .and_then(|opts| opts.get("apiKey"))
            .and_then(Value::as_str)
        {
            let token = clean_secret(raw, saw_encrypted);
            if !token.is_empty() {
                return token;
            }
        }
    }
    String::new()
}

pub fn extract(root: &Value, remark: &str) -> Result<Extracted> {
    if !root.is_object() {
        return Err(Error::http(400, "ZCode 凭据存储必须是对象"));
    }
    check_owner_fields(root)?;

    let mut nested = Vec::new();
    for key in ["auth", "secret", "credentials", "data"] {
        if let Some(item) = root.get(key) {
            if item.is_object() {
                check_owner_fields(item)?;
                nested.push(item.clone());
            } else if let Some(raw) = item.as_str().filter(|s| !s.trim().is_empty()) {
                if let Ok(parsed) = serde_json::from_str::<Value>(raw) {
                    if parsed.is_object() {
                        check_owner_fields(&parsed)?;
                        nested.push(parsed);
                    }
                }
            }
        }
    }

    let mut sources: Vec<&Value> = nested.iter().collect();
    sources.push(root);
    let providers = config_providers(root, nested.first());
    let mut saw_encrypted = false;

    let active_provider = first_text(&sources, &["oauth:active_provider"], &mut saw_encrypted);
    if !active_provider.is_empty() && !matches!(active_provider.as_str(), FAMILY | "zai_cn") {
        return Err(Error::http(
            400,
            "这份 ZCode 凭据属于国际版（Z.AI），请切换到「ZCode 国际版」导入",
        ));
    }

    let mut access = first_secret(
        &sources,
        &["accessToken", "access_token", "apiKey", "api_key"],
        &mut saw_encrypted,
    );
    if access.is_empty() {
        access = coding_key_from_creds(&sources, &mut saw_encrypted);
    }
    if access.is_empty() {
        access = provider_api_key(
            providers,
            &["builtin:bigmodel-coding-plan", "builtin:bigmodel"],
            &mut saw_encrypted,
        );
    }

    let mut jwt = first_secret(
        &sources,
        &["jwt", "token", "zcodejwttoken", "zcodeJwtToken", "zcode_jwt_token"],
        &mut saw_encrypted,
    );
    if jwt.is_empty() {
        jwt = provider_api_key(providers, &["builtin:bigmodel-start-plan"], &mut saw_encrypted);
    }

    let mut oauth_access = first_secret(
        &sources,
        &[
            "oauthAccessToken",
            "oauth_access_token",
            "bizToken",
            "biz_token",
            "oauth:bigmodel:access_token",
        ],
        &mut saw_encrypted,
    );
    let mut bigmodel_customer_id = first_text(
        &sources,
        &["bigmodelCustomerId", "bigmodel_customer_id"],
        &mut saw_encrypted,
    );
    if let Some(linked) = parse_user_info(&sources, "oauth:linked_bigmodel", &mut saw_encrypted) {
        if oauth_access.is_empty() {
            let linked_token = clean_secret(
                &text(&linked, &["accessToken", "access_token"]),
                &mut saw_encrypted,
            );
            if !linked_token.is_empty() {
                oauth_access = linked_token;
            }
        }
        if bigmodel_customer_id.is_empty() {
            bigmodel_customer_id = text(&linked, &["customerId", "customer_id"]);
        }
    }
    let oauth_refresh = first_secret(
        &sources,
        &[
            "oauthRefreshToken",
            "oauth_refresh_token",
            "refreshToken",
            "refresh_token",
            "oauth:bigmodel:refresh_token",
        ],
        &mut saw_encrypted,
    );
    let zai_cn_access = first_secret(
        &sources,
        &[
            "zaiCnAccessToken",
            "zai_cn_access_token",
            "oauth:zai_cn:access_token",
        ],
        &mut saw_encrypted,
    );
    let zai_cn_refresh = first_secret(
        &sources,
        &[
            "zaiCnRefreshToken",
            "zai_cn_refresh_token",
            "oauth:zai_cn:refresh_token",
        ],
        &mut saw_encrypted,
    );
    let explicit_oauth_provider = first_text(
        &sources,
        &["oauthProvider", "oauth_provider"],
        &mut saw_encrypted,
    );
    let oauth_provider = if matches!(active_provider.as_str(), "zai_cn" | FAMILY) {
        active_provider.clone()
    } else if matches!(explicit_oauth_provider.as_str(), "zai_cn" | FAMILY) {
        explicit_oauth_provider
    } else if !zai_cn_access.is_empty() {
        "zai_cn".to_string()
    } else {
        String::new()
    };

    if active_provider.is_empty()
        && access.is_empty()
        && oauth_access.is_empty()
        && zai_cn_access.is_empty()
        && !has_family_signals(&sources, providers, FAMILY)
        && has_family_signals(&sources, providers, OTHER_FAMILY)
    {
        return Err(Error::http(
            400,
            "这份 ZCode 凭据属于国际版（Z.AI），请切换到「ZCode 国际版」导入",
        ));
    }

    let user_info = parse_user_info(&sources, "oauth:bigmodel:user_info", &mut saw_encrypted)
        .or_else(|| parse_user_info(&sources, "oauth:zai_cn:user_info", &mut saw_encrypted));
    let mut user_id = first_user_id(&sources);
    if user_id.is_empty() {
        if let Some(info) = &user_info {
            user_id = ["id", "userId", "user_id"]
                .iter()
                .find_map(|key| {
                    let v = &info[*key];
                    v.as_str()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                        .or_else(|| v.as_u64().map(|n| n.to_string()))
                })
                .or_else(|| {
                    info.get("rawProfile").map(account::user).filter(|s| !s.is_empty())
                })
                .unwrap_or_default();
        }
    }

    let mut email = first_text(&sources, &["email"], &mut saw_encrypted);
    if email.is_empty() {
        if let Some(info) = &user_info {
            email = text(info, &["email"]);
            if email.is_empty() {
                email = text(&info["rawProfile"], &["email"]);
            }
        }
    }

    let mut name = remark.trim().to_string();
    if name.is_empty() {
        name = first_text(&sources, &["name"], &mut saw_encrypted);
    }
    if name.is_empty() {
        if let Some(info) = &user_info {
            name = text(info, &["displayName", "username", "name"]);
            if name.is_empty() {
                name = text(&info["rawProfile"], &["name", "username"]);
            }
        }
    }

    let explicit_mid = first_text(&sources, &["deviceMid", "device_mid"], &mut saw_encrypted);
    let virtual_mid = first_text(&sources, &["virtual_device_mid", "virtualDeviceMid"], &mut saw_encrypted);
    let explicit_plan = first_text(&sources, &["zcodePlan"], &mut saw_encrypted);
    if !explicit_plan.is_empty() && !matches!(explicit_plan.as_str(), CODING | START) {
        return Err(Error::http(
            400,
            "ZCode 套餐通道无效，请选择编码套餐或套餐池",
        ));
    }

    let coding_enabled = providers
        .and_then(|map| map.get("builtin:bigmodel-coding-plan"))
        .and_then(|entry| entry.get("enabled"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let start_enabled = providers
        .and_then(|map| map.get("builtin:bigmodel-start-plan"))
        .and_then(|entry| entry.get("enabled"))
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let pat_location = pat_location_from_creds(&sources, &mut saw_encrypted);
    let pat_mode = first_text(&sources, &["codingKeyMode"], &mut saw_encrypted) == account::PAT_MODE;
    let pat_expires_at = sources.iter().find_map(|source| {
        super::network::integer(&source["codingPatExpiresAt"]).filter(|value| *value > 0)
    });

    Ok(Extracted {
        access,
        jwt,
        oauth_provider,
        oauth_access,
        oauth_refresh,
        zai_cn_access,
        zai_cn_refresh,
        bigmodel_customer_id,
        user_id,
        name,
        email,
        explicit_mid,
        virtual_mid,
        explicit_plan,
        config_prefers_start: start_enabled && !coding_enabled,
        saw_encrypted,
        pat_location,
        pat_mode,
        pat_expires_at,
    })
}
