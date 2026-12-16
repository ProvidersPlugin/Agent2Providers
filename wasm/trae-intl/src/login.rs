//! TRAE 国际版浏览器 PKCE OAuth 登录（跨桌面/网页/容器通用，手动粘贴回调地址完成换票）。
//! 同时兼容 `authCode`/`code`（PKCE 换票）与新版回调直接返回 `userJwt`/`refreshToken` 两种形态。

use std::collections::BTreeMap;

use agent2api_wasm_sdk::{
    self as sdk, json,
    state::{Scope, Snapshot},
    Error, Result, Value,
};
use sha2::{Digest, Sha256};

use super::{account, client, credentials, device, endpoints, errors, headers, i18n, profile, refresh, util};

const KEY: &str = "oauth-intl";
const TTL: i64 = 600_000;
pub const CODE_EXCHANGE_STOP: &str = "trae_oauth_code_exchange_stopped";

fn encode(value: &str) -> String {
    let mut out = String::new();
    for b in value.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(char::from(b))
            }
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn load() -> Result<Snapshot> {
    let state = sdk::state::get(Scope::Login, KEY, 1)?;
    if !state.compatible {
        return Err(Error::http(409, "TRAE 国际版登录状态已变化，请重新发起"));
    }
    Ok(state)
}

fn random_port() -> Result<u16> {
    let bytes = util::random(2)?;
    let raw = u16::from_be_bytes([bytes[0], bytes[1]]);
    Ok(49152 + (raw % 15000))
}

fn build_auth_url(ctx: &Value) -> String {
    let variant = credentials::variant(ctx);
    let values: Vec<(&str, String, bool)> = vec![
        ("login_version", "1".into(), false),
        (
            "auth_from",
            if variant == "solo-intl" { "solo" } else { "trae" }.into(),
            false,
        ),
        ("login_channel", "native_ide".into(), false),
        ("plugin_version", endpoints::PLUGIN_VERSION.into(), true),
        ("auth_type", "local".into(), false),
        ("client_id", endpoints::client_id(variant).into(), false),
        ("redirect", "0".into(), false),
        ("login_trace_id", util::text(ctx, &["trace"]), true),
        ("auth_callback_url", util::text(ctx, &["callback"]), false),
        ("machine_id", util::text(ctx, &["machineId"]), true),
        ("device_id", util::text(ctx, &["deviceId"]), true),
        ("x_device_id", util::text(ctx, &["deviceId"]), true),
        ("x_machine_id", util::text(ctx, &["machineId"]), true),
        ("x_device_type", util::text(ctx, &["platform"]), true),
        ("x_env", "prod".into(), true),
        ("x_app_version", endpoints::AUTH_IDE_VERSION.into(), true),
        ("x_app_type", "stable".into(), true),
        ("code_challenge", util::text(ctx, &["challenge"]), true),
        ("code_challenge_method", "S256".into(), false),
    ];
    format!(
        "{}/authorization?{}",
        endpoints::WEB,
        values
            .into_iter()
            .map(|(k, v, e)| format!("{k}={}", if e { encode(&v) } else { v }))
            .collect::<Vec<_>>()
            .join("&")
    )
}

pub fn start(params: &Value) -> Result<Value> {
    let flow = params["flow"]
        .as_str()
        .filter(|s| !s.is_empty() && s.len() <= 256)
        .ok_or_else(|| Error::http(400, "TRAE 国际版登录流程标识无效"))?;
    let previous = load()?;
    let payload = params["payload"]
        .get("inputs")
        .filter(|v| v.is_object())
        .unwrap_or(&params["payload"]);
    let variant = credentials::check_variant(&util::text(payload, &["variant"]))?;
    let locale = params["payload"]["locale"].as_str().unwrap_or("zh-CN");

    let verifier = util::b64url(&util::random(48)?);
    let challenge = util::b64url(&Sha256::digest(verifier.as_bytes()));
    let mut ctx = device::generate()?;
    ctx["verifier"] = json!(verifier);
    ctx["challenge"] = json!(challenge);
    ctx["trace"] = json!(util::uuid()?);
    ctx["machineId"] = json!(util::random_hex(16)?);
    ctx["deviceId"] = json!(util::digits(19)?);
    ctx["platform"] = json!(headers::platform()?);
    ctx["callback"] = json!(format!("http://127.0.0.1:{}{}", random_port()?, endpoints::CALLBACK_PATH));
    ctx["variant"] = json!(variant);
    ctx["phase"] = json!("pending");
    ctx["deadline"] = json!(util::now()?.saturating_add(TTL));

    let url = build_auth_url(&ctx);
    if !sdk::state::compare_exchange(Scope::Login, KEY, 1, previous.revision, ctx, TTL)? {
        return Err(Error::http(409, "TRAE 国际版登录状态已变化，请重新发起"));
    }

    Ok(json!({
        "flow": flow,
        "url": url,
        "poll_interval_ms": 0,
        "external_browser": true,
        "allowed_hosts": [],
        "instructions": i18n::web(locale),
        "login_ui": {
            "browserMode": "external",
            "manualCallback": true,
            "callbackInput": "url",
            "captureCallback": false,
            "cookieCapture": null
        }
    }))
}

fn parse_query_map(raw: &str) -> Result<BTreeMap<String, String>> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(Error::http(400, "请粘贴完整的回调地址"));
    }
    let parsed = url::Url::parse(trimmed)
        .or_else(|_| url::Url::parse(&format!("http://127.0.0.1/authorize?{trimmed}")))
        .map_err(|_| Error::http(400, "TRAE 国际版回调地址格式无效"))?;
    let mut map = BTreeMap::new();
    for (k, v) in parsed.query_pairs() {
        if !v.is_empty() {
            map.insert(k.into_owned(), v.into_owned());
        }
    }
    Ok(map)
}

fn exchange_code(ctx: &Value, code: &str) -> Result<Value> {
    let variant = credentials::variant(ctx);
    let public = util::text(ctx, &["devicePublicKey"]);
    let private = util::text(ctx, &["devicePrivateKey"]);
    device::validate(&public, &private)?;
    let verifier = util::text(ctx, &["verifier"]);
    let body = json!({
        "ClientID": endpoints::client_id(variant),
        "AuthCode": code,
        "CodeVerifier": verifier,
        "IDEVersion": endpoints::IDE_VERSION,
        "DeviceInfo": {
            "DeviceID": ctx["deviceId"],
            "MachineID": ctx["machineId"],
            "PlatformCode": endpoints::platform_code(variant),
            "DeviceType": "PC",
            "DeviceName": "",
            "DeviceModel": "",
            "ClientVersion": endpoints::IDE_VERSION,
            "DevicePublicKey": public,
            "DeviceBrand": "",
            "DeviceCPU": "",
            "OSInfo": ctx["platform"],
            "OSVersion": ""
        }
    });
    let reply = client::post(
        &format!("{}{}", endpoints::ACCOUNT, endpoints::EXCHANGE),
        headers::oauth(Some("")),
        &body,
    )?;
    if !(200..300).contains(&reply.status) || errors::failed(&reply.body) {
        return Err(errors::upstream(reply.status, &reply.body).with_code(CODE_EXCHANGE_STOP));
    }
    refresh::token_fields(&reply.body)
}

pub fn callback(params: &Value) -> Result<Value> {
    let snapshot = load()?;
    let ctx = &snapshot.value;
    if ctx["phase"] != "pending"
        || ctx["deadline"]
            .as_i64()
            .is_none_or(|at| util::now().map_or(true, |now| now >= at))
    {
        return Err(Error::http(409, "TRAE 国际版登录已过期或已完成，请重新发起"));
    }

    let raw_input = [
        params["payload"]["callbackUrl"].as_str(),
        params["payload"]["url"].as_str(),
        params["payload"]["code"].as_str(),
        params["payload"]["input"].as_str(),
        params["payload"].as_str(),
    ]
    .into_iter()
    .flatten()
    .map(str::trim)
    .find(|s| !s.is_empty())
    .unwrap_or("");

    let query = parse_query_map(raw_input)?;
    if let Some(err) = query.get("error").filter(|v| !v.is_empty()) {
        let desc = query
            .get("error_description")
            .map(String::as_str)
            .unwrap_or(err.as_str());
        return Err(Error::http(400, format!("TRAE 国际版授权被拒绝：{desc}")));
    }

    // 标记为处理中，避免同一授权码重复兑换
    let mut exchanging = ctx.clone();
    exchanging["phase"] = json!("done");
    if !sdk::state::compare_exchange(Scope::Login, KEY, 1, snapshot.revision, exchanging, TTL)? {
        return Err(Error::http(409, "TRAE 国际版登录状态已变化，未重复换票"));
    }

    let variant = credentials::variant(ctx);
    let mut secret = json!({
        "variant": variant,
        "deviceId": ctx["deviceId"],
        "machineId": ctx["machineId"],
        "devicePublicKey": ctx["devicePublicKey"],
        "devicePrivateKey": ctx["devicePrivateKey"],
        "authClientId": endpoints::client_id(variant),
    });

    if let Some(code) = ["authCode", "auth_code", "AuthCode", "code"]
        .iter()
        .find_map(|k| query.get(*k))
        .filter(|v| !v.is_empty())
    {
        let fields = exchange_code(ctx, code)?;
        for (k, v) in fields.as_object().into_iter().flatten() {
            secret[k] = v.clone();
        }
    } else if let Some(user_jwt) = query.get("userJwt") {
        let parsed: Value = serde_json::from_str(user_jwt)
            .map_err(|_| Error::http(400, "TRAE 国际版回调中的 userJwt 格式无效"))?;
        let token = util::text(&parsed, &["Token", "token", "accessToken"]);
        let refresh_tok = util::text(&parsed, &["RefreshToken", "refreshToken"]);
        if !token.is_empty() {
            secret["accessToken"] = json!(token);
        }
        if !refresh_tok.is_empty() {
            secret["refreshToken"] = json!(refresh_tok);
        }
        if let Some(at) = ["TokenExpireAt", "tokenExpireAt"]
            .iter()
            .find_map(|k| util::millis(&parsed[*k]))
        {
            secret["expiresAt"] = json!(at);
        }
    } else if let Some(refresh_tok) = query.get("refreshToken") {
        secret["refreshToken"] = json!(refresh_tok);
        let fields = refresh::exchange(&secret)?;
        for (k, v) in fields.as_object().into_iter().flatten() {
            secret[k] = v.clone();
        }
    } else {
        return Err(Error::http(
            400,
            "TRAE 国际版回调地址中未找到 authCode / userJwt / refreshToken，请确认粘贴了完整跳转链接",
        ));
    }

    if let Some(user_info) = query.get("userInfo") {
        if let Ok(info) = serde_json::from_str::<Value>(user_info) {
            let projected = profile::project(&info);
            for key in ["region", "apiHost", "nickname", "enterpriseId"] {
                let value = if key == "region" {
                    credentials::region(&projected)
                } else {
                    util::text(&projected, &[key])
                };
                if !value.is_empty() {
                    secret[key] = json!(value);
                }
            }
        }
    }

    let parsed = credentials::parse(&secret)?;
    let fetched = profile::fetch(&parsed)?;
    let mut final_secret = parsed;
    for key in ["uid", "nickname", "enterpriseId", "region", "apiHost"] {
        let value = if key == "region" {
            credentials::region(&fetched)
        } else {
            util::text(&fetched, &[key])
        };
        if !value.is_empty() {
            final_secret[key] = json!(value);
        }
    }
    let normalized = account::normalized(credentials::parse(&final_secret)?, "oauth", None)?;
    Ok(sdk::login::done(normalized))
}

pub fn poll(_params: &Value) -> Result<Value> {
    Ok(json!({ "state": "pending" }))
}

pub fn cancel(_params: &Value) -> Result<Value> {
    if let Ok(state) = load() {
        if !state.value.is_null() {
            let _ = sdk::state::compare_exchange(
                Scope::Login,
                KEY,
                1,
                state.revision,
                json!({ "phase": "cancelled" }),
                60_000,
            );
        }
    }
    Ok(Value::Null)
}

pub fn stops_retry(body: &Value) -> bool {
    [
        body.get("providerCode"),
        body.get("code"),
        body.pointer("/error/providerCode"),
        body.pointer("/error/code"),
    ]
    .into_iter()
    .flatten()
    .any(|value| value.as_str() == Some(CODE_EXCHANGE_STOP))
}
