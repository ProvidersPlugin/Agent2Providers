//! 旧JWT可续期；IAM无旧刷新授权，不能使用残留refreshToken。
//! 本机只读导入与独立授权的固定续期写回分开，所有账号来自显式宿主上下文。
//! 部分协议处理参考magpie-community MIT实现，保留许可证于licenses/。

mod account;
mod balance;
mod chat;
mod checkin;
mod config;
mod conversation;
mod credentials;
mod desktop;
mod endpoints;
mod errors;
mod expiry;
mod fallback;
mod iam;
mod image_size;
mod images;
mod jwt;
mod ledger;
mod login;
mod model_shape;
mod models;
mod network;
mod onboarding;
mod reasoning;
mod refresh_api;
mod refresh_state;
mod session;
mod stream;
mod util;
mod verification;

use agent2api_wasm_sdk::{json, Error, Result, Value};
agent2api_wasm_sdk::export_provider!(handle);

fn metadata() -> Value {
    use agent2api_wasm_sdk::error_rules::{
        attach, attach_semantics, class, class_scoped, rule, semantic, SEMANTIC_QUOTA_EXHAUSTED,
        SEMANTIC_REFRESH_UNCONFIRMED, SEMANTIC_RELOGIN_REQUIRED, SEMANTIC_SERVICE_RESTRICTED,
    };
    let meta = json!({ "id": "raccoon", "label": "小浣熊", "order": 7,
        "capabilities": { "chat": true, "stateful": false, "refresh": true, "model_refresh": true, "usage": true,
            "checkin": true, "claims": true, "web_login": true, "sse_model_rewrite": true, "sse_strip_newline_chunks": false,
            "anonymous_default_session": false, "system_proxy_when_unset": false, "refresh_uses_account": true,
            "supports_default_model": false, "env_credentials": false },
        "login_methods": [
            { "kind": "browser", "button": "网页登录", "hint": "桌面应用或本机网页面板自动接回；远程网页和手机端授权后复制回调地址粘贴即可" },
            { "kind": "token", "label": "登录态JSON", "placeholder": "粘贴auth.json或Access Token", "extra_fields": [] },
            { "kind": "desktop", "button": "导入本机登录态", "hint": "读取所连接网关电脑的官方登录文件；本机续期与安全写回需另行授权，IAM 凭据仍须重新登录" }
        ],
        "account_features": { "usage": true, "credit_detail": true, "credit_expiry": true, "identifier": ["userId", "uid"], "expiry": ["expiresAt", "tokenExpiresAt"] },
        "checkin": { "description": "每日积分领取：支持新版人机验证领取，并在账单核对到账", "daily": true, "modes": ["checkin"], "onboarding": true },
        "usage_query": { "concurrency": 1, "min_interval_ms": 1000 },
        "default_models": fallback::models(), "settings_schema": config::schema(), "settings_group": { "label": "小浣熊" } });
    let meta = attach(
        meta,
        vec![
            class("balance", &[402], &["raccoon_balance", "1000007"]),
            class("rate_limit", &[429], &["raccoon_rate_limited"]),
            class("auth", &[401], &["raccoon_auth"]),
            class("content", &[], &["raccoon_content_blocked"]),
            class_scoped(
                "unsupported",
                &[403],
                &[errors::CODE_MODEL_SERVICE_DENIED, "200114"],
                "account",
            ),
            class_scoped("unsupported", &[403], &[errors::CODE_EDGE_403], "account"),
        ],
        vec![
            rule(
                errors::CODE_MODEL_SERVICE_DENIED,
                "账号模型服务受限（200114）",
                "上游拒绝当前账号访问模型服务（200114），并非登录过期、刷新凭据无法解除；冷却该账号并立即切换其他可用账号。",
                "unsupported",
                &[403],
                errors::CODE_MODEL_SERVICE_DENIED,
                "switch_account",
                "fixed",
                300,
                true,
                1800,
                "account",
            ),
            rule(
                errors::CODE_EDGE_403,
                "边缘防火墙或出口 IP 拦截（403）",
                "出口 IP 或请求触发上游防火墙拦截（HTTP 403），并非登录过期；短时冷却当前账号并自动切换其他可用账号。",
                "unsupported",
                &[403],
                errors::CODE_EDGE_403,
                "switch_account",
                "fixed",
                60,
                true,
                600,
                "account",
            ),
        ],
    );
    attach_semantics(
        meta,
        vec![
            semantic(SEMANTIC_RELOGIN_REQUIRED, &["raccoon_iam_relogin"]),
            semantic(
                SEMANTIC_REFRESH_UNCONFIRMED,
                &["raccoon_refresh_unconfirmed"],
            ),
            semantic(SEMANTIC_QUOTA_EXHAUSTED, &["raccoon_balance"]),
            semantic(
                SEMANTIC_SERVICE_RESTRICTED,
                &[errors::CODE_MODEL_SERVICE_DENIED],
            ),
        ],
    )
}
fn handle(method: &str, params: Value) -> Result<Value> {
    match method {
        "init" => Ok(json!([metadata()])),
        "provider.info" => Ok(metadata()),
        "ping" => Ok(json!(true)),
        "admin.action" if params["action"] == "auth.methods" => Ok(login::methods(
            params["payload"]["locale"].as_str().unwrap_or("zh-CN"),
        )),
        "admin.action" if params["action"] == "quota.sources" => {
            Ok(balance::sources(&params["payload"]["report"]))
        }
        "admin.action" if params["action"] == "claim.verification.poll" => {
            verification::poll(&params["payload"])
        }
        "admin.action" if params["action"] == "claim.verification.complete" => {
            verification::complete(&params["payload"])
        }
        "account.normalize" => account::normalize(&params),
        "account.view" => Ok(account::view(&params["secret"])),
        "account.identity" => Ok(json!(account::identity(&params["secret"]))),
        "token.ensure" => Ok(json!(session::ensure(false)?.credential.token)),
        "token.refresh" => Ok(json!(session::ensure(true)?.credential.token)),
        "token.expiring" => Ok(json!(session::expiring(agent2api_wasm_sdk::expiring_lead(&params, 0))?)),
        "login.start" => login::start(&params),
        "login.poll" => login::poll(&params),
        "login.callback" => login::callback(&params),
        "login.cancel" => login::cancel(&params),
        "models.list" => models::list(&params),
        "models.refresh" => models::refresh(&params),
        "usage.query" => balance::query(),
        "checkin.claim" => checkin::claim(params["manual"].as_bool().unwrap_or(false)),
        "claim.status" => onboarding::status(),
        "claim" => onboarding::claim(),
        "conversation" => {
            chat::forward(&params)?;
            Ok(Value::Null)
        }
        "chat.policy" => Ok(json!({ "respectModelCooldown": true })),
        "images.capabilities" => Ok(json!({ "generation": true, "editing": true })),
        "images.generate" => images::generate(&params, false),
        "images.edit" => images::generate(&params, true),
        "reasoning_patch" => Ok(reasoning::patch(
            params["level"].as_str().unwrap_or(""),
            params["model"].as_str().unwrap_or(""),
            &params["body"],
        )),
        "outbound_reasoning" => Ok(reasoning::outbound(&params["body"])),
        "classify" => Ok(errors::classify(
            params["status"]
                .as_u64()
                .and_then(|value| u16::try_from(value).ok())
                .unwrap_or(502),
            &params["body"],
        )),
        "is_error_response" => {
            let status = params["status"].as_u64().unwrap_or(502);
            let json = params["headers"]
                .as_object()
                .into_iter()
                .flatten()
                .any(|(key, value)| {
                    key.eq_ignore_ascii_case("content-type")
                        && value.as_str().is_some_and(|value| {
                            let mime = value
                                .split(';')
                                .next()
                                .unwrap_or("")
                                .trim()
                                .to_ascii_lowercase();
                            mime == "application/json" || mime.ends_with("+json")
                        })
                });
            Ok(json!(!(200..300).contains(&status) || json))
        }
        "refusal_markers" => Ok(json!({ "finishes": [], "markers": [] })),
        "error.policy" | "retry_advice" => Ok(Value::Null),
        "retry.decision" => Ok(json!({ "action": "default" })),
        "cooldown_models" => Ok(json!({ "models": [] })),
        _ => Err(Error::unsupported()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_info_declares_403_classifications_rules_and_semantics() {
        let info = handle("provider.info", json!({})).expect("provider.info 应返回元数据");
        assert_eq!(info["account_features"]["credit_expiry"], json!(true));

        let classes = info["error_classifications"]
            .as_array()
            .expect("应声明 error_classifications");
        let denied_class = classes
            .iter()
            .find(|item| {
                item["codes"].as_array().is_some_and(|codes| {
                    codes.iter().any(|c| c == errors::CODE_MODEL_SERVICE_DENIED)
                        && codes.iter().any(|c| c == "200114")
                })
            })
            .expect("应声明 200114 / raccoon_model_service_denied 分类");
        assert_eq!(denied_class["kind"], json!("unsupported"));
        assert_eq!(denied_class["statuses"], json!([403]));
        assert_eq!(denied_class["scope"], json!("account"));

        let edge_class = classes
            .iter()
            .find(|item| {
                item["codes"]
                    .as_array()
                    .is_some_and(|codes| codes.iter().any(|c| c == errors::CODE_EDGE_403))
            })
            .expect("应声明 raccoon_edge_403 分类");
        assert_eq!(edge_class["kind"], json!("unsupported"));
        assert_eq!(edge_class["statuses"], json!([403]));
        assert_eq!(edge_class["scope"], json!("account"));

        let rules = info["error_rules"]
            .as_array()
            .expect("应声明 error_rules");
        let denied_rule = rules
            .iter()
            .find(|item| item["id"] == errors::CODE_MODEL_SERVICE_DENIED)
            .expect("应声明 raccoon_model_service_denied 规则");
        assert_eq!(denied_rule["kind"], json!("unsupported"));
        assert_eq!(denied_rule["statuses"], json!([403]));
        assert_eq!(denied_rule["code"], json!(errors::CODE_MODEL_SERVICE_DENIED));
        assert_eq!(denied_rule["action"], json!("switch_account"));
        assert_eq!(denied_rule["cooldown"], json!("fixed"));
        assert_eq!(denied_rule["fallbackSeconds"], json!(300));
        assert_eq!(denied_rule["exponential"], json!(true));
        assert_eq!(denied_rule["fallbackCapSeconds"], json!(1800));
        assert_eq!(denied_rule["scope"], json!("account"));

        let edge_rule = rules
            .iter()
            .find(|item| item["id"] == errors::CODE_EDGE_403)
            .expect("应声明 raccoon_edge_403 规则");
        assert_eq!(edge_rule["kind"], json!("unsupported"));
        assert_eq!(edge_rule["statuses"], json!([403]));
        assert_eq!(edge_rule["code"], json!(errors::CODE_EDGE_403));
        assert_eq!(edge_rule["action"], json!("switch_account"));
        assert_eq!(edge_rule["cooldown"], json!("fixed"));
        assert_eq!(edge_rule["fallbackSeconds"], json!(60));
        assert_eq!(edge_rule["exponential"], json!(true));
        assert_eq!(edge_rule["fallbackCapSeconds"], json!(600));
        assert_eq!(edge_rule["scope"], json!("account"));

        let semantics = info["error_semantics"]
            .as_array()
            .expect("应声明 error_semantics");
        let restricted = semantics
            .iter()
            .find(|item| item["semantic"] == "service_restricted")
            .expect("应声明 service_restricted 语义");
        assert_eq!(
            restricted["codes"],
            json!([errors::CODE_MODEL_SERVICE_DENIED])
        );

        let relogin = semantics
            .iter()
            .find(|item| item["semantic"] == "relogin_required")
            .expect("应保留 relogin_required 语义");
        let relogin_codes = relogin["codes"].as_array().expect("relogin codes");
        assert!(!relogin_codes.iter().any(|c| c == errors::CODE_MODEL_SERVICE_DENIED));
        assert!(!relogin_codes.iter().any(|c| c == errors::CODE_EDGE_403));
    }
}
