//! Antigravity 独立 WASM 插件（纯官方 `agy` ACP 通道）：
//! 所有对话、思考、图片输入、工具调用、模型目录、配额查询、令牌续期与账号登录均通过主程序受控能力
//! `antigravity.acp.v1` 调用未修改的官方 `agy` CLI 完成，彻底移除高风控的直连 CloudCode 反代与直连生图。
//! 无缝兼容存量旧账号凭证（Google refresh token）。

mod account;
mod aliases;
mod argon;
mod catalog_shape;
mod catalog_variants;
mod chat;
mod credentials;
mod desktop_launch;
mod errors;
mod i18n;
mod login;
mod model_quotas;
mod model_rules;
mod models;
mod reasoning;
mod refresh;
mod settings;
mod tasks;
mod tiers;
mod usage;
mod usage_windows;
mod util;

use agent2api_wasm_sdk::{self as sdk, json, Error, Result, Value};
pub const PROVIDER_ID: &str = "antigravity";
sdk::export_provider!(handle);

fn metadata() -> Value {
    use sdk::error_rules::{
        attach, attach_semantics, class, rule, semantic, SEMANTIC_ACCOUNT_INELIGIBLE,
        SEMANTIC_NO_USAGE_RETRY, SEMANTIC_QUOTA_EXHAUSTED, SEMANTIC_RELOGIN_REQUIRED,
        SEMANTIC_SERVICE_RESTRICTED, SEMANTIC_VERIFICATION_REQUIRED,
    };
    let meta = json!({
        "id": PROVIDER_ID,
        "label": "Antigravity",
        "order": 29,
        "capabilities": {
            "chat": true,
            "stateful": false,
            "refresh": true,
            "model_refresh": true,
            "usage": true,
            "checkin": false,
            "claims": false,
            "web_login": true,
            "sse_model_rewrite": true,
            "sse_strip_newline_chunks": false,
            "anonymous_default_session": false,
            "system_proxy_when_unset": true,
            "refresh_uses_account": true,
            "supports_default_model": false,
            "env_credentials": false
        },
        "login_methods": [
            { "kind": "browser", "button": "官方 CLI 登录", "hint": "通过官方 Antigravity CLI (agy) 发起 Google 登录并粘贴页面显示的授权码" },
            { "kind": "token", "label": "登录凭据", "placeholder": "粘贴 Google refresh token（1// 开头）或官方令牌 JSON", "extra_fields": [] }
        ],
        "account_features": { "usage": true, "identifier": ["userId"], "long_lived": true },
        "settings_group": settings::group(),
        "settings_schema": settings::schema(),
        "desktop_launch": desktop_launch::summary(),
        "default_models": catalog_shape::fallback()
    });
    let meta = attach(
        meta,
        vec![
            class("quota", &[429], &["antigravity_quota"]),
            class(
                "auth",
                &[401],
                &[
                    "antigravity_credentials",
                    "antigravity_scope_relogin",
                    "antigravity_eligibility",
                    "antigravity_verification_required",
                    "antigravity_service_restricted",
                    "antigravity_account_action",
                ],
            ),
            class("transient", &[500, 503, 504], &["antigravity_transient"]),
            class("content", &[], &["antigravity_content_blocked"]),
        ],
        vec![
            rule(
                "ag_scope_relogin",
                "旧凭证缺少新版官方权限（401）",
                "旧账号缺少新版官方 agy 所需的权限范围，冷却该账号并切换其他账号，重新登录一次即可恢复。",
                "auth",
                &[401],
                "antigravity_scope_relogin",
                "switch_account",
                "fixed",
                1800,
                true,
                7200,
                "account",
            ),
            rule(
                "ag_verification_required",
                "官方账号待验证（403）",
                "账号需要完成官方页面验证时，冷却该账号并切换其他账号。",
                "auth",
                &[403],
                "antigravity_verification_required",
                "switch_account",
                "fixed",
                1800,
                true,
                7200,
                "account",
            ),
            rule(
                "ag_account_action",
                "官方账号服务受限（403）",
                "账号在官方侧受限时，冷却该账号并切换其他账号。",
                "auth",
                &[403],
                "antigravity_service_restricted",
                "switch_account",
                "fixed",
                1800,
                true,
                7200,
                "account",
            ),
        ],
    );
    attach_semantics(
        meta,
        vec![
            semantic(
                SEMANTIC_RELOGIN_REQUIRED,
                &["antigravity_credentials", "antigravity_scope_relogin"],
            ),
            semantic(
                SEMANTIC_VERIFICATION_REQUIRED,
                &[
                    "antigravity_verification_required",
                    "antigravity_account_action",
                    "usage_verification_required",
                ],
            ),
            semantic(
                SEMANTIC_SERVICE_RESTRICTED,
                &["antigravity_service_restricted"],
            ),
            semantic(SEMANTIC_ACCOUNT_INELIGIBLE, &["antigravity_eligibility"]),
            semantic(SEMANTIC_QUOTA_EXHAUSTED, &["antigravity_quota"]),
            semantic(SEMANTIC_NO_USAGE_RETRY, &["usage_unavailable"]),
        ],
    )
}

fn status(params: &Value) -> u16 {
    params["status"]
        .as_u64()
        .and_then(|s| u16::try_from(s).ok())
        .unwrap_or(502)
}

fn handle(method: &str, params: Value) -> Result<Value> {
    match method {
        "init" => Ok(json!([metadata()])),
        "provider.info" => Ok(metadata()),
        "ping" => Ok(json!(true)),
        "admin.action" if params["action"] == "auth.methods" => Ok(i18n::methods(
            params["payload"]["locale"].as_str().unwrap_or("zh-CN"),
        )),
        "admin.action" if params["action"] == "quota.sources" => Ok(usage_windows::sources(
            params["payload"]
                .get("report")
                .unwrap_or(&params["payload"]),
        )),
        "tasks.list" => Ok(tasks::list()),
        "tasks.categories" => Ok(tasks::categories()),
        "tasks.run" => tasks::run(&params),
        "desktop.launch.check" => desktop_launch::check(),
        "desktop.launch.prepare" => desktop_launch::prepare(),
        "account.normalize" => account::normalize(&params),
        "account.view" => Ok(account::view(&params["secret"])),
        "account.identity" => Ok(json!(account::identity(&params["secret"]))),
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
        "images.capabilities" => Ok(json!({ "generation": false, "editing": false })),
        "classify" => Ok(errors::classify(status(&params), &params["body"])),
        "is_error_response" => Ok(json!(
            status(&params) >= 400 || errors::failed(&params["body"])
        )),
        "error.policy" => {
            let error = errors::upstream(status(&params), &params["body"]);
            Ok(json!({ "stop": errors::local(&error) }))
        }
        "retry.decision" => Ok(errors::retry(&params)),
        "retry_advice" => Ok(errors::advice(&params)),
        "cooldown_models" => Ok(json!({ "models": [] })),
        "refusal_markers" => Ok(json!({ "finishes": [], "markers": [] })),
        "reasoning_patch" => Ok(reasoning::patch(&params)),
        _ => Err(Error::unsupported()),
    }
}
