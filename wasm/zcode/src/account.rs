use super::network::{self, text};
use agent2api_wasm_sdk::{self as sdk, json, AccountLock, Error, Result, Value};
use base64::Engine;

pub const CODING: &str = "coding-plan";
pub const START: &str = "start-plan";
pub const PAT_MODE: &str = "project-access-token";
pub const PAT_RENEW_LEAD_MS: i64 = 120_000;

pub fn decode(value: &Value) -> Result<Value> {
    let value = if let Some(text) = value.as_str() {
        serde_json::from_str(text).map_err(|_| Error::http(400, "ZCode 凭据存储不是有效 JSON"))?
    } else {
        value.clone()
    };
    if !value.is_object() {
        return Err(Error::http(400, "ZCode 凭据存储必须是对象"));
    }
    let prefix = text(&value, &["idPrefix"]);
    if !prefix.is_empty() && prefix != "zcode-user-" {
        return Err(Error::http(400, "这份 ZCode 凭据不属于国内版"));
    }
    Ok(value)
}

pub fn record() -> Result<Value> {
    let mut record = sdk::account()?;
    record["secret"] = decode(&record["secret"])?;
    Ok(record)
}

pub fn strip_bearer(value: &str) -> String {
    let mut value = value.trim();
    while value
        .get(..7)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("bearer "))
    {
        value = value[7..].trim();
    }
    value.to_string()
}

pub fn access(secret: &Value) -> String {
    strip_bearer(&text(
        secret,
        &["accessToken", "access_token", "apiKey", "api_key"],
    ))
}
pub fn jwt(secret: &Value) -> String {
    strip_bearer(&text(secret, &["jwt", "token"]))
}
pub fn user(secret: &Value) -> String {
    ["userId", "user_id"]
        .iter()
        .find_map(|key| {
            let value = &secret[*key];
            value
                .as_str()
                .map(str::trim)
                .filter(|id| !id.is_empty())
                .map(str::to_string)
                .or_else(|| value.as_u64().map(|id| id.to_string()))
        })
        .unwrap_or_default()
}
pub fn mid(secret: &Value) -> String {
    text(secret, &["deviceMid", "device_mid"])
}
pub fn plan(secret: &Value) -> &str {
    if secret["zcodePlan"].as_str().map(str::trim) == Some(START) {
        START
    } else {
        CODING
    }
}
pub fn label(plan: &str) -> &str {
    if plan == START {
        "套餐池（Start Plan）"
    } else {
        "编码套餐（Coding Plan）"
    }
}

pub fn require_current(record: &Value) -> Result<()> {
    let current = self::record()?;
    if current["id"] != record["id"]
        || current["identity"] != record["identity"]
        || current["secret"] != record["secret"]
    {
        return Err(Error::http(409, "ZCode 账号或凭据已变化，请重试当前操作"));
    }
    Ok(())
}

pub fn identity(secret: &Value) -> String {
    let id = user(secret);
    if id.is_empty() {
        String::new()
    } else {
        format!("{}{id}", text(secret, &["idPrefix"]))
    }
}

pub fn is_pat(secret: &Value) -> bool {
    text(secret, &["codingKeyMode"]) == PAT_MODE
}

pub fn pat_location(secret: &Value) -> Option<(String, String, String, String)> {
    if !is_pat(secret) {
        return None;
    }
    let org_id = text(secret, &["codingKeyOrgId"]);
    let project_id = text(secret, &["codingKeyProjectId"]);
    let key_id = text(secret, &["codingKeyId"]);
    let oauth = strip_bearer(&text(
        secret,
        &["oauthAccessToken", "oauth_access_token", "bizToken", "biz_token"],
    ));
    if org_id.is_empty() || project_id.is_empty() || key_id.is_empty() || oauth.is_empty() {
        return None;
    }
    Some((org_id, project_id, key_id, oauth))
}

pub fn can_refresh_pat(secret: &Value) -> bool {
    plan(secret) == CODING && pat_location(secret).is_some()
}

pub fn pat_expires_at(secret: &Value) -> Option<i64> {
    if let Some(raw) = network::integer(&secret["codingPatExpiresAt"]).filter(|value| *value > 0) {
        let ms = if raw > 100_000_000_000 {
            raw
        } else {
            raw.saturating_mul(1000)
        };
        return Some(ms);
    }
    let token = access(secret);
    if token.is_empty() {
        None
    } else {
        expiry(&token)
    }
}

pub fn pat_expiring(secret: &Value, min_lead_ms: i64) -> bool {
    if pat_location(secret).is_none() {
        return false;
    }
    if access(secret).is_empty() {
        return true;
    }
    let lead = PAT_RENEW_LEAD_MS.max(min_lead_ms.max(0));
    match pat_expires_at(secret) {
        Some(exp) => exp.saturating_sub(lead) <= sdk::now(),
        None => true,
    }
}

pub fn expiring_within(secret: &Value, min_lead_ms: i64) -> bool {
    can_refresh_pat(secret) && pat_expiring(secret, min_lead_ms)
}

pub fn stable_secret_for_binding(secret: &Value) -> Value {
    if !is_pat(secret) {
        return secret.clone();
    }
    let mut stable = secret.clone();
    if let Some(map) = stable.as_object_mut() {
        map.remove("accessToken");
        map.remove("codingPatExpiresAt");
    }
    stable
}

pub fn token_expired_at(token: &str, now_ms: i64, skew_ms: i64) -> bool {
    expiry(token).is_some_and(|at| now_ms.saturating_add(skew_ms.max(0)) >= at)
}

fn expiry(token: &str) -> Option<i64> {
    let payload = token.split('.').nth(1)?.trim_end_matches('=');
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload)
        .ok()?;
    let value: Value = serde_json::from_slice(&bytes).ok()?;
    let exp = network::number(&value["exp"])?;
    let ms = if exp > 1e12 { exp } else { exp * 1000.0 };
    (ms > 0.0 && ms <= i64::MAX as f64).then_some(ms as i64)
}

pub fn view(secret: &Value) -> Result<Value> {
    let access = access(secret);
    let jwt = jwt(secret);
    let token = if plan(secret) == START {
        &jwt
    } else if access.is_empty() {
        &jwt
    } else {
        &access
    };
    let uid = user(secret);
    let name = text(secret, &["name", "email"]);
    let name = if name.is_empty() {
        if uid.is_empty() {
            "ZCode 国内版".to_string()
        } else {
            format!("ZCode 国内版 · {uid}")
        }
    } else {
        name
    };
    if [&name, &uid].iter().any(|public| {
        [
            &access,
            &jwt,
            &strip_bearer(&text(
                secret,
                &["oauthAccessToken", "oauth_access_token", "bizToken", "biz_token"],
            )),
            &strip_bearer(&text(
                secret,
                &[
                    "oauthRefreshToken",
                    "oauth_refresh_token",
                    "refreshToken",
                    "refresh_token",
                ],
            )),
            &strip_bearer(&text(
                secret,
                &["zaiCnAccessToken", "zai_cn_access_token"],
            )),
            &strip_bearer(&text(
                secret,
                &["zaiCnRefreshToken", "zai_cn_refresh_token"],
            )),
        ]
        .iter()
        .any(|token| token.len() >= 8 && public.contains(token.as_str()))
    }) {
        return Err(Error::http(400, "ZCode 公开账号字段不能包含完整凭据"));
    }
    let tail: String = token
        .chars()
        .rev()
        .take(4)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    let refreshable = can_refresh_pat(secret);
    let mut view = json!({ "name": name, "userId": uid, "edition": "国内版", "zcodePlan": plan(secret),
        "plan": plan(secret), "planLabel": label(plan(secret)), "tokenTail": tail,
        "desktopLaunchAvailable": super::desktop_launch::is_available(secret),
        "hasSession": !token.is_empty() || refreshable, "canRefresh": refreshable, "canClaim": !jwt.is_empty() });
    let expires = if plan(secret) == CODING && refreshable {
        pat_expires_at(secret)
    } else {
        expiry(token)
    };
    if let Some(expires) = expires {
        view["expiresAt"] = json!(expires);
    }
    Ok(view)
}

pub fn normalized(secret: Value) -> Result<Value> {
    Ok(
        json!({ "identity": identity(&secret), "public": view(&secret)?, "secret": secret, "desktop": false }),
    )
}

pub fn normalize(params: &Value) -> Result<Value> {
    let source = &params["source"];
    let payload = match source["kind"].as_str() {
        Some("manual") => {
            let value = &source["payload"];
            let value = if value["inputs"].is_object() {
                &value["inputs"]
            } else {
                value
            };
            if let Some(raw) = value["credentialJson"]
                .as_str()
                .filter(|text| !text.trim().is_empty())
            {
                serde_json::from_str(raw)
                    .map_err(|_| Error::http(400, "ZCode 凭据 JSON 格式错误"))?
            } else {
                value.clone()
            }
        }
        Some("file_text") => serde_json::from_str(source["content"].as_str().unwrap_or(""))
            .map_err(|_| Error::http(400, "请导入含 accessToken / jwt 的 JSON 凭据"))?,
        _ => {
            return Err(Error::http(
                400,
                "ZCode 请使用网页登录、手动凭据或 JSON 文本导入",
            ))
        }
    };
    let requested_method = source["payload"]["methodIndex"].as_u64();
    if let Some(index) = requested_method {
        if !matches!(index, 1 | 2) {
            return Err(Error::http(400, "网页登录请通过授权流程发起"));
        }
    }
    let payload = decode(&payload)?;
    let remark = text(params, &["name"]);
    let mut extracted = super::import_credentials::extract(&payload, &remark)?;
    let mut resolved_pat: Option<super::login_key::PatLocation> = None;
    if extracted.access.is_empty() && !extracted.oauth_access.is_empty() {
        if extracted.jwt.is_empty() {
            let resolved = super::login_key::resolve_coding_key(
                &extracted.oauth_access,
                extracted.pat_location.as_ref(),
                true,
            )?;
            if !resolved.access_token.is_empty() {
                extracted.access = resolved.access_token;
            }
            resolved_pat = resolved.pat;
        } else {
            match super::login_key::resolve_coding_key(
                &extracted.oauth_access,
                extracted.pat_location.as_ref(),
                false,
            ) {
                Ok(resolved) => {
                    if !resolved.access_token.is_empty() {
                        extracted.access = resolved.access_token;
                    }
                    resolved_pat = resolved.pat;
                }
                Err(error) if error.code.as_deref() == Some("forbidden") => return Err(error),
                _ => {}
            }
        }
    }
    let access = extracted.access;
    let jwt = extracted.jwt;
    if access.is_empty() && jwt.is_empty() {
        if extracted.saw_encrypted {
            return Err(Error::http(
                400,
                "凭据中的令牌为 ZCode 本机加密格式（enc:v1 / enc:v2），当前环境无法直接明文解析；请优先使用网页登录，或在同一台电脑上使用「从 zcode-switch 导入」导入可解密的备份",
            ));
        }
        return Err(Error::http(
            400,
            "请至少提供编码套餐 API Key（accessToken）或套餐池 JWT（两者二选一即可）",
        ));
    }
    for token in [&access, &jwt] {
        if token.len() > 32 * 1024 || token.contains(['\r', '\n', '\0']) {
            return Err(Error::http(400, "ZCode 凭据长度或格式无效"));
        }
    }
    if requested_method == Some(1) && extracted.explicit_plan == START && jwt.is_empty() {
        return Err(Error::http(
            400,
            "套餐池通道需要填写 Start Plan JWT；若仅使用编码套餐，请将套餐通道切换为编码套餐",
        ));
    }
    let mid = if !extracted.explicit_mid.is_empty() {
        if !network::uuid_shape(&extracted.explicit_mid) {
            return Err(Error::http(400, "ZCode 设备标识必须是 UUID"));
        }
        extracted.explicit_mid
    } else if !extracted.virtual_mid.is_empty() && network::uuid_shape(&extracted.virtual_mid) {
        extracted.virtual_mid
    } else {
        network::uuid()?
    };
    let mut uid = extracted.user_id;
    if uid.is_empty() && !jwt.is_empty() {
        uid = super::desktop_launch::jwt_user_id(&jwt);
    }
    if uid.is_empty() && !extracted.oauth_access.is_empty() {
        uid = super::desktop_launch::jwt_user_id(&extracted.oauth_access);
    }
    let chosen_plan = if !access.is_empty() && jwt.is_empty() {
        CODING
    } else if access.is_empty() && !jwt.is_empty() {
        START
    } else if extracted.explicit_plan == START {
        START
    } else if extracted.explicit_plan == CODING {
        CODING
    } else if extracted.config_prefers_start {
        START
    } else {
        CODING
    };
    let mut secret = json!({ "accessToken": access, "jwt": jwt, "deviceMid": mid,
        "userId": uid, "idPrefix": "zcode-user-", "zcodePlan": chosen_plan });
    if let Some(pat) = resolved_pat {
        secret["codingKeyMode"] = json!(PAT_MODE);
        secret["codingKeyOrgId"] = json!(pat.org_id);
        secret["codingKeyProjectId"] = json!(pat.project_id);
        secret["codingKeyId"] = json!(pat.api_key_id);
        secret["codingPatExpiresAt"] = json!(pat.expires_at_ms);
    } else if extracted.pat_mode {
        if let Some((org_id, project_id, key_id)) = extracted.pat_location {
            secret["codingKeyMode"] = json!(PAT_MODE);
            secret["codingKeyOrgId"] = json!(org_id);
            secret["codingKeyProjectId"] = json!(project_id);
            secret["codingKeyId"] = json!(key_id);
            if let Some(exp) = extracted.pat_expires_at {
                secret["codingPatExpiresAt"] = json!(exp);
            }
        }
    }
    if !extracted.oauth_provider.is_empty() {
        secret["oauthProvider"] = json!(extracted.oauth_provider);
    }
    if !extracted.oauth_access.is_empty()
        && extracted.oauth_access.len() <= 32 * 1024
        && !extracted.oauth_access.contains(['\r', '\n', '\0'])
    {
        secret["oauthAccessToken"] = json!(extracted.oauth_access);
    }
    if !extracted.oauth_refresh.is_empty()
        && extracted.oauth_refresh.len() <= 32 * 1024
        && !extracted.oauth_refresh.contains(['\r', '\n', '\0'])
    {
        secret["oauthRefreshToken"] = json!(extracted.oauth_refresh);
    }
    if !extracted.zai_cn_access.is_empty()
        && extracted.zai_cn_access.len() <= 32 * 1024
        && !extracted.zai_cn_access.contains(['\r', '\n', '\0'])
    {
        secret["zaiCnAccessToken"] = json!(extracted.zai_cn_access);
    }
    if !extracted.zai_cn_refresh.is_empty()
        && extracted.zai_cn_refresh.len() <= 32 * 1024
        && !extracted.zai_cn_refresh.contains(['\r', '\n', '\0'])
    {
        secret["zaiCnRefreshToken"] = json!(extracted.zai_cn_refresh);
    }
    if !extracted.bigmodel_customer_id.is_empty()
        && extracted.bigmodel_customer_id.len() <= 256
        && !extracted.bigmodel_customer_id.chars().any(char::is_control)
    {
        secret["bigmodelCustomerId"] = json!(extracted.bigmodel_customer_id);
    }
    if !extracted.name.is_empty() {
        secret["name"] = json!(extracted.name);
    }
    if !extracted.email.is_empty() {
        secret["email"] = json!(extracted.email);
    }
    normalized(secret)
}

fn refresh_pat_inner(force: bool, require_coding_plan: bool) -> Result<String> {
    let before = record()?;
    let before_secret = &before["secret"];
    if require_coding_plan && plan(before_secret) != CODING {
        return Err(Error::http(
            400,
            "ZCode 套餐池（Start Plan）登录态不支持自动续期，请重新登录该账号",
        )
        .with_code("unsupported"));
    }
    if pat_location(before_secret).is_none() {
        return Err(Error::http(
            400,
            "该 ZCode 账号使用静态 API Key，无需自动续期；如已失效请重新登录",
        )
        .with_code("unsupported"));
    }
    let _lock = AccountLock::acquire()?;
    let current = sdk::account()?;
    let mut secret = decode(&current["secret"])?;
    if !force
        && current["secret"] != before["secret"]
        && !pat_expiring(&secret, PAT_RENEW_LEAD_MS)
        && !access(&secret).is_empty()
    {
        return Ok(access(&secret));
    }
    if !current["secret"].is_object() {
        return Err(Error::http(
            400,
            "旧 ZCode 字符串凭据无法写入项目访问令牌，请重新登录",
        ));
    }
    let Some((org_id, project_id, key_id, oauth)) = pat_location(&secret) else {
        return Err(Error::http(400, "ZCode 项目访问令牌位置信息缺失，请重新登录"));
    };
    let (token, expires_at_ms) =
        super::login_key::mint_project_token(&org_id, &project_id, &key_id, &oauth)?;
    secret["accessToken"] = json!(token);
    secret["codingPatExpiresAt"] = json!(expires_at_ms);
    let mut public = view(&secret)?;
    if let Some(name) = current["public"]["name"].as_str() {
        public["name"] = json!(name);
    }
    let result = sdk::host(
        "account.update",
        json!({ "expect": current["secret"], "secret": secret, "public": public }),
    )?;
    if result["updated"] != true {
        let latest = record()?;
        let latest_token = access(&latest["secret"]);
        if !latest_token.is_empty() {
            return Ok(latest_token);
        }
        return Err(Error::http(409, "ZCode 账号已变化，请重试"));
    }
    Ok(token)
}

pub fn refresh_pat() -> Result<String> {
    refresh_pat_inner(true, true)
}

pub fn refresh_pat_for_coding(force: bool) -> Result<String> {
    refresh_pat_inner(force, false)
}

pub fn ensure() -> Result<String> {
    let record = record()?;
    let secret = &record["secret"];
    if plan(secret) == CODING && can_refresh_pat(secret) {
        if pat_expiring(secret, PAT_RENEW_LEAD_MS) {
            match refresh_pat_inner(false, true) {
                Ok(token) => return Ok(token),
                Err(error) => {
                    let hard_fail = matches!(
                        error.code.as_deref(),
                        Some("forbidden" | "refresh_token_expired" | "zcode_pat_disabled")
                    );
                    let current = access(secret);
                    if !hard_fail
                        && !current.is_empty()
                        && pat_expires_at(secret).is_some_and(|exp| exp > sdk::now())
                    {
                        return Ok(current);
                    }
                    return Err(error);
                }
            }
        }
        return Ok(access(secret));
    }
    let token = if plan(secret) == START {
        jwt(secret)
    } else {
        access(secret)
    };
    if token.is_empty() {
        return Err(Error::http(
            400,
            format!(
                "ZCode {}凭据字段缺失，请检查账号导入内容",
                label(plan(secret))
            ),
        ));
    }
    if expiry(&token).is_some_and(|at| at <= sdk::now()) {
        return Err(
            Error::http(401, "ZCode 当前套餐通道的登录态已过期，请重新登录")
                .with_code("authentication_error"),
        );
    }
    Ok(token)
}

pub fn with_device() -> Result<Value> {
    let before = record()?;
    if !mid(&before["secret"]).is_empty() {
        return Ok(before);
    }
    let _lock = AccountLock::acquire()?;
    let current = sdk::account()?;
    let mut secret = decode(&current["secret"])?;
    if !mid(&secret).is_empty() {
        let mut current = current;
        current["secret"] = secret;
        return Ok(current);
    }
    // 宿主 CAS 只接受对象原值；不能把旧字符串原值偷偷改成不同的比较对象。
    if !current["secret"].is_object() {
        return Err(Error::http(
            400,
            "旧 ZCode 字符串凭据缺少设备标识，请通过 JSON 导入重新保存",
        ));
    }
    secret["deviceMid"] = json!(network::uuid()?);
    let mut public = view(&secret)?;
    if let Some(name) = current["public"]["name"].as_str() {
        public["name"] = json!(name);
    }
    let result = sdk::host(
        "account.update",
        json!({ "expect": current["secret"], "secret": secret, "public": public }),
    )?;
    if result["updated"] != true {
        return Err(Error::http(409, "ZCode 账号已变化，请重试"));
    }
    let mut next = current;
    next["secret"] = secret;
    Ok(next)
}
