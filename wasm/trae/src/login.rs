//! Trae 国内版浏览器 PKCE OAuth 登录（通用托管本地回环 `trae.pkce.v2`）。
//! 复用宿主通用无 state 随机高位端口回调监听，保留 Trae 官方设备密钥绑定与权威身份核验。

use agent2api_wasm_sdk::{
    self as sdk, json,
    login::managed,
    state::{Scope, Snapshot},
    Error, Result, Value,
};

use super::{account, callback as cb, credentials, endpoints, i18n, oauth, profile, util};

const KEY: &str = "oauth-cn";
const LOOPBACK_PROFILE: &str = "trae.pkce.v2";
const AUTH_ORIGIN: &str = "https://www.trae.cn";
const TTL: i64 = 600_000;

fn load() -> Result<Snapshot> {
    let state = sdk::state::get(Scope::Login, KEY, 1)?;
    if !state.compatible {
        return Err(Error::http(409, "Trae 登录状态已变化，请重新发起"));
    }
    Ok(state)
}

fn parse_variant(params: &Value) -> Result<&'static str> {
    let empty = json!({});
    let payload = params.get("payload").unwrap_or(&empty);
    let inputs = payload
        .get("inputs")
        .filter(|v| v.is_object())
        .unwrap_or(&empty);
    if inputs
        .as_object()
        .is_none_or(|fields| fields.keys().any(|key| key != "variant"))
    {
        return Err(Error::http(
            400,
            "Trae 本次登录只接受明确的 solo 或 cn；未知或国际版不会改成国内版",
        )
        .with_code("trae_managed_variant_invalid"));
    }
    match inputs.get("variant") {
        None => Ok("solo"),
        Some(Value::String(value)) if value == "solo" => Ok("solo"),
        Some(Value::String(value)) if value == "cn" => Ok("cn"),
        _ => Err(Error::http(
            400,
            "Trae 本次登录只接受明确的 solo 或 cn；未知或国际版不会改成国内版",
        )
        .with_code("trae_managed_variant_invalid")),
    }
}

pub fn start(params: &Value) -> Result<Value> {
    let flow = params["flow"]
        .as_str()
        .filter(|s| !s.is_empty() && s.len() <= 256 && s.starts_with("managed_"))
        .ok_or_else(|| Error::http(400, "Trae 登录流程标识无效"))?;
    let context = managed::context()?;
    if context.provider != crate::PROVIDER_ID || context.method_index != 0 || context.flow != flow {
        return Err(Error::http(409, "Trae 托管登录上下文不匹配，请重新发起"));
    }

    let previous = load()?;
    let variant = parse_variant(params)?;
    let locale = params["payload"]["locale"].as_str().unwrap_or("zh-CN");

    let lease = managed::open_loopback(LOOPBACK_PROFILE, &context.interaction)?;
    let mut ctx = oauth::context(variant, &lease.callback_url)?;
    let url = oauth::authorization(AUTH_ORIGIN, &ctx)?;
    let step = managed::publish_browser(
        &context.interaction,
        i18n::web_title(locale),
        i18n::web(locale),
        &url,
        &lease.lease_id,
    )?;

    ctx["flow"] = json!(context.flow);
    ctx["phase"] = json!("pending");
    ctx["deadline"] = json!(context.expires_at);
    ctx["interactionId"] = step["id"].clone();

    let ttl = context
        .expires_at
        .saturating_sub(util::now()?)
        .clamp(1_000, TTL);
    if !sdk::state::compare_exchange(Scope::Login, KEY, 1, previous.revision, ctx, ttl)? {
        return Err(Error::http(409, "Trae 登录状态已变化，请重新发起"));
    }

    Ok(json!({
        "flow": context.flow,
        "url": "",
        "poll_interval_ms": 1500,
        "external_browser": true,
        "allowed_hosts": [],
        "instructions": i18n::web(locale),
        "interaction": step
    }))
}

pub fn callback(_params: &Value) -> Result<Value> {
    let snapshot = load()?;
    let ctx = &snapshot.value;
    if ctx["phase"] != "pending"
        || ctx["deadline"]
            .as_i64()
            .is_none_or(|at| util::now().map_or(true, |now| now >= at))
    {
        return Err(Error::http(409, "Trae 登录已过期或已完成，请重新发起"));
    }
    let context = managed::context()?;
    if ctx["flow"].as_str() != Some(context.flow.as_str())
        || ctx["interactionId"].as_str() != Some(context.interaction.as_str())
    {
        return Err(Error::http(409, "Trae 登录步骤已变化，请重新发起"));
    }

    let raw_input = managed::take_callback_input()?.url;
    let expected_callback = util::text(ctx, &["callback"]);
    let parsed = cb::parse(&raw_input, &expected_callback)?;
    if parsed.denied {
        let _ = sdk::state::compare_exchange(
            Scope::Login,
            KEY,
            1,
            snapshot.revision,
            json!({ "phase": "cancelled" }),
            60_000,
        );
        return Ok(json!({
            "state": "failed",
            "message": "Trae 官方授权已取消或被拒绝"
        }));
    }

    // 兑换授权码前先置位完成态，避免同一授权码重放。
    let mut exchanging = ctx.clone();
    exchanging["phase"] = json!("done");
    if !sdk::state::compare_exchange(Scope::Login, KEY, 1, snapshot.revision, exchanging, TTL)? {
        return Err(Error::http(409, "Trae 登录状态已变化，未重复换票"));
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

    let fields = oauth::exchange(ctx, &parsed.code, &parsed.login_host, || Ok(()))?;
    for (key, value) in fields.as_object().into_iter().flatten() {
        secret[key] = value.clone();
    }

    let parsed_secret = credentials::parse_strict(&secret)?;
    let fetched = profile::fetch_checked(&parsed_secret, || Ok(()))?;
    let mut final_secret = parsed_secret;
    for key in ["uid", "nickname", "enterpriseId"] {
        let value = util::text(&fetched, &[key]);
        if !value.is_empty() {
            final_secret[key] = json!(value);
        }
    }
    let normalized = account::normalized(credentials::parse(&final_secret)?, "oauth", None)?;
    profile::login_result(sdk::login::done(normalized))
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_cn_variants_and_rejects_unknown() {
        assert_eq!(parse_variant(&json!({})).ok(), Some("solo"));
        assert_eq!(
            parse_variant(&json!({ "payload": { "inputs": { "variant": "cn" } } })).ok(),
            Some("cn")
        );
        assert_eq!(
            parse_variant(&json!({ "payload": { "inputs": { "variant": "solo" } } })).ok(),
            Some("solo")
        );
        let err = parse_variant(&json!({ "payload": { "inputs": { "variant": "intl" } } }))
            .expect_err("intl must be rejected");
        assert_eq!(err.code.as_deref(), Some("trae_managed_variant_invalid"));
    }
}
