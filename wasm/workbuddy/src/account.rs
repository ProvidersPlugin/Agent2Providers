//! 显式本机导入是一次性快照，与原生一致；后续不读本机、不使用环境变量旁路。
//! uid/identity、组织和授权字段保持原契约，公开视图仅令牌尾号。
use super::{desktop, endpoints, util};
use agent2api_wasm_sdk::{self as sdk, json, AccountLock, Error, Result, Value};

pub const CHANNEL_DESKTOP: &str = "desktop";
pub const CHANNEL_CLI: &str = "cli";

pub fn is_cli(secret: &Value) -> bool {
    match secret
        .get("channel")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(channel) if channel.eq_ignore_ascii_case(CHANNEL_CLI) => true,
        Some(_) => false,
        None => secret
            .get("platform")
            .and_then(Value::as_str)
            .is_some_and(|platform| platform.trim().eq_ignore_ascii_case(CHANNEL_CLI)),
    }
}

fn parse_channel(payload: &Value) -> Result<bool> {
    if let Some(raw) = payload
        .get("channel")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if raw.eq_ignore_ascii_case(CHANNEL_CLI) {
            return Ok(true);
        }
        if raw.eq_ignore_ascii_case(CHANNEL_DESKTOP) {
            return Ok(false);
        }
        return Err(Error::http(400, "WorkBuddy 国内版通道类型无效"));
    }
    Ok(payload
        .get("platform")
        .and_then(Value::as_str)
        .is_some_and(|platform| platform.trim().eq_ignore_ascii_case(CHANNEL_CLI)))
}

pub fn identity(secret: &Value) -> String {
    let uid = util::text(secret, &["uid"]);
    if uid.is_empty() {
        String::new()
    } else {
        format!("user-{uid}")
    }
}
fn nested(payload: &Value, group: &str, keys: &[&str]) -> String {
    let inside = util::text(&payload[group], keys);
    if inside.is_empty() {
        util::text(payload, keys)
    } else {
        inside
    }
}
fn valid_device_field(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && !value.chars().any(|c| c.is_whitespace() || c.is_control())
}

pub fn device_id(secret: &Value) -> String {
    let raw = util::text(secret, &["deviceId", "device_id"]);
    if valid_device_field(&raw) { raw } else { String::new() }
}

pub fn machine_id(secret: &Value) -> String {
    let raw = util::text(secret, &["machineId", "machine_id"]);
    if valid_device_field(&raw) { raw } else { String::new() }
}

#[cfg(test)]
pub fn device_name(secret: &Value) -> String {
    let id = device_id(secret);
    if id.is_empty() {
        return String::new();
    }
    let prefix = if is_cli(secret) { "linux" } else { "win" };
    let short: String = id.chars().filter(|c| c.is_ascii_alphanumeric()).take(8).collect();
    if short.is_empty() {
        if is_cli(secret) { "codebuddy-cli".into() } else { "workbuddy-desktop".into() }
    } else {
        format!("{prefix}-{short}")
    }
}

fn fill_device_fields(secret: &mut Value) -> Result<bool> {
    let mut changed = false;
    if device_id(secret).is_empty() {
        secret["deviceId"] = json!(util::uuid()?);
        changed = true;
    }
    if machine_id(secret).is_empty() {
        secret["machineId"] = json!(util::random_hex(32)?);
        changed = true;
    }
    Ok(changed)
}

pub fn ensure_device(record: &Value, mut secret: Value, already_locked: bool) -> Result<(Value, Value)> {
    if !device_id(&secret).is_empty() && !machine_id(&secret).is_empty() {
        return Ok((record.clone(), secret));
    }
    let _guard = if already_locked {
        None
    } else {
        AccountLock::acquire().ok()
    };
    let latest_record = sdk::account().unwrap_or_else(|_| record.clone());
    let mut candidate = if latest_record["secret"].is_object() {
        latest_record["secret"].clone()
    } else {
        secret.clone()
    };
    let existing_dev = device_id(&candidate);
    let existing_mid = machine_id(&candidate);
    if !existing_dev.is_empty() && !existing_mid.is_empty() {
        secret["deviceId"] = json!(existing_dev);
        secret["machineId"] = json!(existing_mid);
        return Ok((latest_record, secret));
    }
    let changed = fill_device_fields(&mut candidate)?;
    let new_dev = device_id(&candidate);
    let new_mid = machine_id(&candidate);
    if changed && latest_record["secret"].is_object() {
        match save(&latest_record, &candidate) {
            Ok(true) => {
                let mut refreshed = latest_record;
                refreshed["secret"] = candidate.clone();
                secret["deviceId"] = json!(new_dev);
                secret["machineId"] = json!(new_mid);
                return Ok((refreshed, secret));
            }
            Ok(false) => {
                if let Ok(reloaded) = sdk::account() {
                    let dev = device_id(&reloaded["secret"]);
                    let mid = machine_id(&reloaded["secret"]);
                    if !dev.is_empty() && !mid.is_empty() {
                        secret["deviceId"] = json!(dev);
                        secret["machineId"] = json!(mid);
                        return Ok((reloaded, secret));
                    }
                }
            }
            Err(_) => {}
        }
    }
    secret["deviceId"] = json!(new_dev);
    secret["machineId"] = json!(new_mid);
    Ok((latest_record, secret))
}

fn text_field(value: &str, max: usize, label: &str) -> Result<()> {
    if value.len() > max || value.chars().any(char::is_control) {
        return Err(Error::http(400, format!("WorkBuddy{label}字段无效或过长")));
    }
    Ok(())
}
pub fn parse(payload: &Value, name: Option<&str>) -> Result<Value> {
    if payload.is_array() {
        return Err(Error::http(
            400,
            "WorkBuddy 凭据格式不正确：仅支持单个账号的 JSON 对象（以 { 开头），不支持列表/数组（以 [ 开头）",
        ));
    }
    if !payload.is_object() {
        return Err(Error::http(
            400,
            "WorkBuddy 凭据格式不正确：内容必须是单个账号的 JSON 对象（以 { 开头）",
        ));
    }
    if payload.to_string().len() > endpoints::MAX_CREDENTIALS {
        return Err(Error::http(400, "WorkBuddy 凭据内容超过 256 KiB 上限"));
    }
    for key in ["edition", "realm", "region"] {
        let edition = util::text(payload, &[key]);
        if !edition.is_empty()
            && !["cn", "china", "mainland", "workbuddy", "zh", "cn-intl"]
                .contains(&edition.to_ascii_lowercase().as_str())
        {
            return Err(Error::http(
                400,
                "该登录态不是WorkBuddy国内版，请使用对应地区插件",
            ));
        }
    }
    // 平台/前缀只做地区识别，不能当协议校验：wb2api 等第三方导出会带自己的
    // 通道名（如 "CLI"），官方 .info 也不写这两个字段。它们不参与请求，解析后
    // 统一按国内版规范值写回，所以这里只拦明确属于国际版的标记。
    if payload
        .get("platform")
        .and_then(|value| value.as_str())
        .is_some_and(|platform| {
            matches!(
                platform.trim().to_ascii_lowercase().as_str(),
                "workbuddy-ai" | "workbuddyai" | "workbuddy.ai"
            )
        })
    {
        return Err(Error::http(400, "这是WorkBuddy国际版登录态，请使用国际版插件"));
    }
    for key in [
        "accessToken",
        "token",
        "access_token",
        "refreshToken",
        "refresh_token",
    ] {
        if payload["auth"]
            .get(key)
            .or_else(|| payload.get(key))
            .is_some_and(|value| value.is_object() && value.get("$wbEncrypted").is_some())
        {
            return Err(Error::http(
                400,
                "WorkBuddy 客户端已加密保存此登录态，无法直接导入；请改用网页登录，不需要手动复制令牌",
            ));
        }
    }
    let token = util::strip(&nested(
        payload,
        "auth",
        &["accessToken", "token", "access_token"],
    ));
    let refresh = util::strip(&nested(payload, "auth", &["refreshToken", "refresh_token"]));
    if token.is_empty()
        || token.len() > 32_768
        || refresh.len() > 32_768
        || token.chars().any(char::is_whitespace)
        || refresh.chars().any(char::is_whitespace)
    {
        return Err(Error::http(
            400,
            "WorkBuddy登录态缺少有效accessToken或令牌格式无效",
        ));
    }
    let uid = nested(payload, "account", &["uid"]);
    text_field(&uid, 256, "账号身份")?;
    if uid.is_empty() {
        return Err(Error::http(400, "WorkBuddy登录态缺少uid，无法标识账号"));
    }
    if util::claims(&token)
        .map(|claims| util::text(&claims, &["sub", "userId", "uid"]))
        .is_some_and(|claimed| !claimed.is_empty() && claimed != uid)
    {
        return Err(Error::http(
            400,
            "WorkBuddy令牌身份与账号uid不一致，未导入另一账号的凭据",
        ));
    }
    let cli = parse_channel(payload)?;
    let mut secret = json!({ "uid": uid, "accessToken": token, "endpoint": endpoints::endpoint(payload)?,
        "edition": "cn", "prefixPath": "/plugin", "platform": if cli { "CLI" } else { "workbuddy" } });
    if cli {
        secret["channel"] = json!(CHANNEL_CLI);
    }
    if !refresh.is_empty() {
        secret["refreshToken"] = json!(refresh);
    }
    for key in [
        "nickname",
        "type",
        "enterpriseId",
        "enterpriseName",
        "departmentFullName",
        "oneidAccountId",
        "idp",
    ] {
        let value = nested(payload, "account", &[key]);
        text_field(&value, 256, key)?;
        if !value.is_empty() {
            secret[key] = json!(value);
        }
    }
    for key in ["domain", "tokenType"] {
        let value = nested(payload, "auth", &[key]);
        text_field(&value, 256, key)?;
        if key == "domain" && !value.is_empty() {
            let domain = url::Url::parse(&value)
                .ok()
                .and_then(|url| url.host_str().map(str::to_string))
                .unwrap_or_else(|| value.to_ascii_lowercase());
            if ["workbuddy.ai", "codebuddy.ai"]
                .iter()
                .any(|intl| domain == *intl || domain.ends_with(&format!(".{intl}")))
            {
                return Err(Error::http(
                    400,
                    "这是WorkBuddy国际版登录态，请使用国际版插件",
                ));
            }
        }
        if !value.is_empty() {
            secret[key] = json!(value);
        }
    }
    for (key, alias) in [
        ("expiresAt", "expires_at"),
        ("refreshExpiresAt", "refresh_expires_at"),
    ] {
        let value = [
            payload["auth"].get(key),
            payload["auth"].get(alias),
            payload.get(key),
            payload.get(alias),
        ]
        .into_iter()
        .flatten()
        .find_map(|value| util::integer(value).filter(|at| *at > 0));
        let token = if key == "expiresAt" { &token } else { &refresh };
        if let Some(at) = value.or_else(|| {
            util::claims(token)
                .and_then(|claims| util::integer(&claims["exp"]))
                .filter(|seconds| *seconds > 0)
                .and_then(|seconds| seconds.checked_mul(1000))
        }) {
            secret[key] = json!(at);
        }
    }
    for (key, alias, label) in [
        ("deviceId", "device_id", "设备ID"),
        ("machineId", "machine_id", "机器ID"),
    ] {
        let candidates = [
            util::text(payload, &[key, alias]),
            nested(payload, "auth", &[key, alias]),
            nested(payload, "account", &[key, alias]),
        ];
        if let Some(value) = candidates.into_iter().find(|v| !v.is_empty()) {
            text_field(&value, 128, label)?;
            if !value.chars().any(char::is_whitespace) {
                secret[key] = json!(value);
            }
        }
    }
    let nickname = util::text(&secret, &["nickname"]);
    let name = name
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| (!nickname.is_empty()).then_some(nickname))
        .unwrap_or_else(|| format!("账号 {}", uid.chars().take(8).collect::<String>()));
    text_field(&name, 400, "备注")?;
    secret["name"] = json!(name.chars().take(100).collect::<String>());
    secret["tokenTail"] = json!(util::tail(&token));
    Ok(secret)
}
pub fn view(secret: &Value) -> Value {
    view_at(secret, sdk::now())
}
fn view_at(secret: &Value, now: i64) -> Value {
    let cli = is_cli(secret);
    let has_refresh = !util::text(secret, &["refreshToken"]).is_empty();
    let can_refresh = has_refresh
        && util::integer(&secret["refreshExpiresAt"]).is_none_or(|at| at <= 0 || at > now);
    let mut value = json!({ "uid": util::text(secret, &["uid"]), "name": util::text(secret, &["name", "nickname"]),
        "nickname": util::text(secret, &["nickname"]), "type": util::text(secret, &["type"]),
        "enterpriseId": util::text(secret, &["enterpriseId"]), "enterpriseName": util::text(secret, &["enterpriseName"]),
        "tokenTail": util::tail(&util::text(secret, &["accessToken"])), "hasRefreshToken": has_refresh, "canRefresh": can_refresh,
        "edition": "cn", "editionLabel": if cli { "CLI" } else { "国内版" }, "channel": if cli { CHANNEL_CLI } else { CHANNEL_DESKTOP },
        "endpoint": secret["endpoint"], "prefixPath": "/plugin",
        "available": !util::text(secret, &["accessToken"]).is_empty(), "expiresAt": secret["expiresAt"], "refreshTokenExpiresAt": secret["refreshExpiresAt"] });
    if value["name"] == "" {
        value["name"] = json!("WorkBuddy国内账号");
    }
    value
}
pub fn bundle(secret: Value) -> Result<Value> {
    let public = view(&secret);
    let display = public.to_string();
    if ["accessToken", "refreshToken"]
        .iter()
        .filter_map(|key| secret[*key].as_str())
        .filter(|v| v.len() > 6)
        .any(|v| display.contains(v))
    {
        return Err(Error::http(
            400,
            "公开账号信息含有令牌，请修改备注或组织名称",
        ));
    }
    Ok(
        json!({ "identity": identity(&secret), "public": public, "secret": secret, "desktop": false }),
    )
}
pub fn normalize(params: &Value) -> Result<Value> {
    let source = &params["source"];
    let payload = match source["kind"].as_str() {
        Some("desktop") => desktop::read()?,
        Some("manual") => {
            let payload = &source["payload"];
            if payload.get("methodIndex").is_none() {
                payload.clone()
            } else if payload["methodIndex"] == 1 {
                let text = payload["inputs"]["credentialJson"]
                    .as_str()
                    .ok_or_else(|| Error::http(400, "请粘贴登录态JSON"))?;
                serde_json::from_str(text).map_err(|_| Error::http(400, "登录态不是有效JSON"))?
            } else {
                return Err(Error::http(400, "此方式不是手动JSON入口"));
            }
        }
        Some("file_text") => serde_json::from_str(source["content"].as_str().unwrap_or(""))
            .map_err(|_| Error::http(400, "请选择官方客户端的文本.info文件"))?,
        _ => return Err(Error::http(400, "WorkBuddy不支持该凭据来源")),
    };
    let mut secret = parse(
        &payload,
        params["name"].as_str().or_else(|| payload["name"].as_str()),
    )?;
    let _ = fill_device_fields(&mut secret)?;
    bundle(secret)
}
pub fn record() -> Result<Value> {
    sdk::account()
}
pub fn save(record: &Value, secret: &Value) -> Result<bool> {
    let validated = parse(secret, secret["name"].as_str())?;
    let mut public = view(&validated);
    if let Some(name) = record["public"]["name"].as_str().filter(|s| !s.is_empty()) {
        public["name"] = json!(name);
    }
    Ok(sdk::host(
        "account.update",
        json!({ "expect": record["secret"], "secret": secret, "public": public }),
    )?["updated"]
        == true)
}
pub fn authority(secret: &Value) -> Value {
    let mut value = json!({ "region": "cn", "endpoint": secret["endpoint"] });
    for key in [
        "uid",
        "type",
        "enterpriseId",
        "oneidAccountId",
        "departmentFullName",
        "idp",
        "domain",
        "tokenType",
    ] {
        if let Some(field) = secret.get(key) {
            value[key] = field.clone();
        }
    }
    if is_cli(secret) {
        value["channel"] = json!(CHANNEL_CLI);
    }
    value
}
pub fn fingerprint(secret: &Value) -> String {
    util::hash(&authority(secret).to_string())
}
pub fn same_auth(a: &Value, b: &Value) -> bool {
    authority(a) == authority(b)
        && a["accessToken"] == b["accessToken"]
        && a["refreshToken"] == b["refreshToken"]
        && a["prefixPath"] == b["prefixPath"]
        && a["platform"] == b["platform"]
}
pub fn personal(secret: &Value) -> bool {
    util::text(secret, &["enterpriseId"]).is_empty()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn view_reports_can_refresh_from_refresh_token_and_expiry() {
        let base = json!({
            "uid": "u-1",
            "name": "测试账号",
            "accessToken": "access-12345678",
            "refreshToken": "refresh-12345678",
            "endpoint": "https://copilot.tencent.com",
            "expiresAt": 2_000_000_i64,
            "refreshExpiresAt": 5_000_000_i64,
        });
        let active = view_at(&base, 1_000_000);
        assert_eq!(active["hasRefreshToken"], json!(true));
        assert_eq!(active["canRefresh"], json!(true));

        let expired = view_at(&base, 5_000_000);
        assert_eq!(expired["hasRefreshToken"], json!(true));
        assert_eq!(expired["canRefresh"], json!(false));

        let mut no_expiry = base.clone();
        no_expiry.as_object_mut().unwrap().remove("refreshExpiresAt");
        assert_eq!(view_at(&no_expiry, 9_000_000)["canRefresh"], json!(true));

        let mut no_refresh = base;
        no_refresh.as_object_mut().unwrap().remove("refreshToken");
        let view_without_refresh = view_at(&no_refresh, 1_000_000);
        assert_eq!(view_without_refresh["hasRefreshToken"], json!(false));
        assert_eq!(view_without_refresh["canRefresh"], json!(false));
    }

    #[test]
    fn cli_and_desktop_channels_preserve_identity_and_separate_endpoints() {
        let desktop = parse(
            &json!({
                "uid": "u-42",
                "accessToken": "tok-desktop-1234",
                "refreshToken": "ref-desktop-1234"
            }),
            None,
        )
        .unwrap();
        assert!(!is_cli(&desktop));
        assert_eq!(desktop["endpoint"], endpoints::ORIGIN);
        assert_eq!(desktop["platform"], "workbuddy");
        assert!(desktop.get("channel").is_none());
        assert_eq!(endpoints::billing_origin(&desktop).unwrap(), endpoints::ORIGIN);
        let desktop_view = view_at(&desktop, 1_000);
        assert_eq!(desktop_view["editionLabel"], "国内版");
        assert_eq!(desktop_view["channel"], CHANNEL_DESKTOP);

        let cli = parse(
            &json!({
                "uid": "u-42",
                "accessToken": "tok-cli-1234",
                "refreshToken": "ref-cli-1234",
                "channel": "cli"
            }),
            None,
        )
        .unwrap();
        assert!(is_cli(&cli));
        assert_eq!(cli["endpoint"], endpoints::CLI_ORIGIN);
        assert_eq!(cli["platform"], "CLI");
        assert_eq!(cli["channel"], CHANNEL_CLI);
        assert_eq!(endpoints::billing_origin(&cli).unwrap(), endpoints::BILL);
        let cli_view = view_at(&cli, 1_000);
        assert_eq!(cli_view["editionLabel"], "CLI");
        assert_eq!(cli_view["channel"], CHANNEL_CLI);

        // 同 uid 切换通道时身份保持一致（支持原地覆盖），但 authority 不同以免旧会话串写。
        assert_eq!(identity(&desktop), identity(&cli));
        assert_ne!(authority(&desktop), authority(&cli));

        // 第三方 CLI 导出带 platform="CLI" 也能自动识别为 CLI 通道。
        let imported_cli = parse(
            &json!({
                "uid": "u-43",
                "accessToken": "tok-cli-5678",
                "platform": "CLI"
            }),
            None,
        )
        .unwrap();
        assert!(is_cli(&imported_cli));
        assert_eq!(imported_cli["endpoint"], endpoints::CLI_ORIGIN);
    }

    #[test]
    fn parse_preserves_device_and_machine_ids_outside_authority() {
        let secret = parse(
            &json!({
                "uid": "u-99",
                "accessToken": "tok-dev-12345678",
                "device_id": "12345678-1234-4123-8123-1234567890ab",
                "machine_id": "0123456789abcdef0123456789abcdef"
            }),
            None,
        )
        .unwrap();
        assert_eq!(device_id(&secret), "12345678-1234-4123-8123-1234567890ab");
        assert_eq!(machine_id(&secret), "0123456789abcdef0123456789abcdef");
        assert_eq!(device_name(&secret), "win-12345678");
        assert!(authority(&secret).get("deviceId").is_none());
        assert!(authority(&secret).get("machineId").is_none());

        let bare = parse(
            &json!({
                "uid": "u-99",
                "accessToken": "tok-dev-12345678"
            }),
            None,
        )
        .unwrap();
        assert_eq!(authority(&secret), authority(&bare));
        assert!(same_auth(&secret, &bare));
    }
}
