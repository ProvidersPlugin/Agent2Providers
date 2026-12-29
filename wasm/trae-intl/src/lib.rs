//! 独立 TRAE 国际版（trae.ai）WASM 提供商插件。
//! 与国内版 `trae` 账号、凭据、域名与模型目录完全隔离；支持 SG / US 双区路由与美元用量查询。
//! 国际版无国内版同类每日签到，显式声明 `checkin: false`。

mod account;
mod chat;
mod credentials;
mod endpoints;
mod headers;
mod i18n;
mod login;
mod models;
mod profile;
mod usage;
mod util;

#[path = "../../trae/src/catalog.rs"]
mod catalog;
#[path = "../../trae/src/client.rs"]
mod client;
#[path = "../../trae/src/device.rs"]
mod device;
#[path = "../../trae/src/errors.rs"]
mod errors;
#[path = "../../trae/src/events.rs"]
mod events;
#[path = "../../trae/src/payload.rs"]
mod payload;
#[path = "../../trae/src/refresh.rs"]
mod refresh;
#[path = "../../trae/src/stream.rs"]
mod stream;
#[path = "../../trae/src/text_tools.rs"]
mod text_tools;
#[path = "../../trae/src/text_tools_parse.rs"]
mod text_tools_parse;
#[path = "../../trae/src/usage_packs.rs"]
mod usage_packs;

use agent2api_wasm_sdk::{self as sdk, json, Error, Result, Value};

pub const PROVIDER_ID: &str = "trae-intl";
sdk::export_provider!(handle);

fn metadata() -> Value {
    use sdk::error_rules::{
        attach, attach_semantics, class, rule, semantic, SEMANTIC_QUOTA_EXHAUSTED,
        SEMANTIC_RELOGIN_REQUIRED,
    };
    let meta = json!({
        "id": PROVIDER_ID,
        "label": "TRAE 国际版",
        "order": 27,
        "capabilities": {
            "chat": true,
            "stateful": true,
            "refresh": true,
            "model_refresh": true,
            "usage": true,
            "checkin": false,
            "claims": false,
            "web_login": true,
            "sse_model_rewrite": false,
            "refresh_uses_account": true,
            "supports_default_model": false,
            "env_credentials": false,
            "anonymous_default_session": false
        },
        "login_methods": [
            { "kind": "browser", "button": "浏览器 PKCE 登录", "hint": i18n::WEB },
            { "kind": "token", "label": "登录凭据", "placeholder": "accessToken 或完整凭据 JSON", "extra_fields": [] }
        ],
        "account_features": {
            "usage": true,
            "credit_detail": true,
            "credit_expiry": true,
            "identifier": ["uid"],
            "expiry": ["expiresAt", "expiresAtMs"],
            "long_lived": false
        },
        "refusal_finishes": ["content_filter"],
        "refusal_markers": [],
        "default_models": []
    });
    let meta = attach(
        meta,
        vec![
            class("quota", &[429], &["trae_plan_limit"]),
            class("rate_limit", &[429], &["trae_rate_limited"]),
            class("auth", &[401], &["trae_session_expired"]),
            class("content", &[], &["trae_content_blocked"]),
            class("unsupported", &[400], &["trae_route_capability"]),
        ],
        vec![
            rule(
                "trae_intl_plan",
                "套餐或模型额度耗尽",
                "当前套餐或模型美元额度不足时冷却该对象并切换可用账号。",
                "quota",
                &[],
                "trae_plan_limit",
                "switch_account",
                "fixed",
                1800,
                true,
                7200,
                "model",
            ),
            rule(
                "trae_intl_route_capability",
                "当前模型能力不支持",
                "当前账号目录下该模型不支持所需能力（如图片输入）；允许尝试其他兼容提供商，但不对 TRAE 国际版整家降权或冷却。",
                "unsupported",
                &[400],
                "trae_route_capability",
                "switch_provider",
                "none",
                60,
                false,
                60,
                "model",
            ),
        ],
    );
    attach_semantics(
        meta,
        vec![
            semantic(
                SEMANTIC_RELOGIN_REQUIRED,
                &["trae_session_expired", "trae_device_rejected"],
            ),
            semantic(SEMANTIC_QUOTA_EXHAUSTED, &["trae_plan_limit"]),
        ],
    )
}

fn handle(method: &str, params: Value) -> Result<Value> {
    match method {
        "init" => Ok(json!([metadata()])),
        "provider.info" => Ok(metadata()),
        "ping" => Ok(json!(true)),
        "admin.action" if params["action"] == "auth.methods" => Ok(i18n::methods(
            params["payload"]["locale"].as_str().unwrap_or("zh-CN"),
        )),
        "admin.action" if params["action"] == "quota.sources" => Ok(usage::sources(
            params["payload"]
                .get("report")
                .unwrap_or(&params["payload"]),
        )),
        "account.normalize" => account::normalize(&params),
        "account.view" => Ok(account::view(&credentials::parse(&params["secret"])?)),
        "account.identity" => Ok(json!(account::identity(&credentials::parse(
            &params["secret"]
        )?))),
        "token.ensure" | "token.refresh" => {
            let record = refresh::ensure(method == "token.refresh", None)?;
            Ok(json!(credentials::token(&credentials::parse(
                &record["secret"]
            )?)?))
        }
        "token.expiring" => Ok(json!(refresh::expiring(sdk::expiring_lead(&params, 0))?)),
        "models.list" => models::list(&params),
        "models.refresh" => models::refresh(&params),
        "usage.query" => usage::query(),
        "login.start" => login::start(&params),
        "login.callback" => login::callback(&params),
        "login.poll" => login::poll(&params),
        "login.cancel" => login::cancel(&params),
        "conversation" => {
            chat::forward(params)?;
            Ok(Value::Null)
        }
        "classify" if login_stopped(&params["body"]) => Ok(json!({
            "kind": "fatal",
            "status": 502,
            "message": "TRAE 国际版本轮授权或身份结果未确认，禁止重兑授权码；请明确重新发起登录",
            "upstream_code": errors::code(&params["body"]),
            "reset_at": null
        })),
        "classify" => Ok(errors::classify(
            params["status"].as_u64().unwrap_or(502) as u16,
            &params["body"],
        )),
        "is_error_response" => Ok(json!(
            params["status"].as_u64().unwrap_or(502) >= 400 || errors::failed(&params["body"])
        )),
        "error.policy" => Ok(json!({
            "stop": params["body"]["providerCode"] == "local_precondition"
                || login_stopped(&params["body"])
        })),
        "retry.decision" if login_stopped(&params["body"]) => Ok(json!({
            "action": "stop",
            "reason": "TRAE 国际版一次授权码或身份结果未确认，不自动重发，请明确重新授权"
        })),
        "retry.decision" => Ok(json!({ "action": "default" })),
        "retry_advice" => Ok(Value::Null),
        "cooldown_models" => Ok(json!({ "models": [] })),
        "refusal_markers" => Ok(json!({ "finishes": ["content_filter"], "markers": [] })),
        "reasoning_patch" => {
            if params["body"].get("reasoning_effort").is_some()
                || params["body"].pointer("/reasoning/effort").is_some()
            {
                Ok(json!({ "action": "skip", "reason": "客户端已指定思考档位" }))
            } else {
                Ok(reasoning_patch(&params))
            }
        }
        "images.capabilities" => Ok(json!({ "generation": false, "editing": false })),
        _ => Err(Error::unsupported()),
    }
}

fn reasoning_patch(params: &Value) -> Value {
    let level = params["level"].as_str().unwrap_or("").trim();
    if level.is_empty()
        || matches!(
            level.to_ascii_lowercase().as_str(),
            "off" | "none" | "disabled"
        )
    {
        return json!({ "action": "skip", "reason": "TRAE 国际版映射绑定不注入关闭思考" });
    }
    let model = params["model"].as_str().unwrap_or("").trim();
    if !model.is_empty() {
        if let Ok(cached) = sdk::catalog::cached() {
            if let Some(entry) = cached["models"]
                .as_array()
                .into_iter()
                .flatten()
                .find(|item| {
                    item["id"]
                        .as_str()
                        .is_some_and(|id| id.eq_ignore_ascii_case(model))
                })
            {
                if let Some(raw_levels) = entry["reasoningEffortLevels"].as_array() {
                    let levels: Vec<String> = raw_levels
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                        .collect();
                    return match catalog::resolve_reasoning_effort(&levels, level) {
                        Some(resolved) => {
                            json!({ "action": "set", "field": "reasoning_effort", "value": resolved })
                        }
                        None => {
                            json!({ "action": "skip", "reason": "TRAE 国际版当前模型不支持所选思考档位" })
                        }
                    };
                }
                if entry["supportsReasoning"] == false {
                    return json!({ "action": "skip", "reason": "TRAE 国际版当前模型不支持思考档位" });
                }
            }
        }
    }
    json!({ "action": "skip", "reason": "TRAE 国际版未在模型目录中确认思考档位，暂不注入" })
}

fn login_stopped(body: &Value) -> bool {
    login::stops_retry(body)
        || [
            body.get("providerCode"),
            body.get("code"),
            body.pointer("/error/providerCode"),
            body.pointer("/error/code"),
        ]
        .into_iter()
        .flatten()
        .any(|value| value.as_str() == Some(profile::IDENTITY_UNCONFIRMED))
}
