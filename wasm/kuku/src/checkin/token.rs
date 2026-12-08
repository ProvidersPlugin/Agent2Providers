//! 优先getJsToken，null/未知格式才回落同源活动页文本。沿用本地最新原生修复。
//! 页面不执行、跳转不跟随、完整响应1MiB上限；签名token不写台账/公开视图/错误。

use super::token_text;
use crate::{credentials::Credentials, endpoints, errors, network, util};
use agent2api_wasm_sdk::{Error, Result, Value};

enum ApiOutcome {
    Token(String),
    Fallback(String),
}

fn inspect_api_result(result: Result<Value>, secrets: &[&str]) -> Result<ApiOutcome> {
    match result {
        Ok(value) => {
            let code = util::integer(&value["errno"]);
            if matches!(code, Some(-6 | 1000004)) {
                return Err(errors::upstream(401, code, &value, secrets));
            }
            if let Some(other) = code.filter(|code| *code != 0) {
                return Ok(ApiOutcome::Fallback(format!("凭证接口返回业务码 {other}")));
            }
            let raw = value
                .pointer("/data/jsToken")
                .or_else(|| value.get("jsToken"))
                .and_then(|value| value.as_str())
                .map(str::trim)
                .filter(|text| !text.is_empty());
            match raw {
                Some(raw) => match token_text::extract(raw) {
                    Some(token) => Ok(ApiOutcome::Token(token)),
                    None => Ok(ApiOutcome::Fallback(
                        "凭证接口返回的 jsToken 格式无法识别".into(),
                    )),
                },
                None => Ok(ApiOutcome::Fallback("凭证接口返回空 jsToken".into())),
            }
        }
        Err(error) if errors::host_stop(&error) || error.status == Some(401) => Err(error),
        Err(error) => {
            let safe = errors::safe_message(&error.message, secrets);
            let reason = if safe.is_empty() {
                format!("凭证接口请求失败（HTTP {}）", error.status.unwrap_or(502))
            } else {
                format!("凭证接口请求失败：{safe}")
            };
            Ok(ApiOutcome::Fallback(reason))
        }
    }
}

fn page_fetch_error(api_reason: &str, error: Error, secrets: &[&str]) -> Error {
    if errors::host_stop(&error) || error.status == Some(401) {
        return error;
    }
    let safe = errors::safe_message(&error.message, secrets);
    let page_detail = if safe.is_empty() {
        format!("活动页读取失败（HTTP {}）", error.status.unwrap_or(502))
    } else {
        format!("活动页读取失败：{safe}")
    };
    Error {
        message: format!("库库签到凭证获取失败（{api_reason}；{page_detail}）"),
        ..error
    }
}

fn missing_token_error(api_reason: &str) -> Error {
    Error::http(
        502,
        format!("库库签到凭证解析失败（{api_reason}；活动页未找到可识别 jsToken，未执行任何脚本）"),
    )
    .with_code("kuku_activity_token_missing")
}

pub fn fetch(c: &Credentials) -> Result<String> {
    let secrets = c.secrets();
    let result = network::get(
        &format!("{}{}", endpoints::BASE, endpoints::ACTIVITY_TOKEN),
        network::activity_headers(c),
        &secrets,
    );
    let api_reason = match inspect_api_result(result, &secrets)? {
        ApiOutcome::Token(token) => return Ok(token),
        ApiOutcome::Fallback(reason) => reason,
    };
    let html = network::activity_page(c).map_err(|error| page_fetch_error(&api_reason, error, &secrets))?;
    token_text::extract(&html).ok_or_else(|| missing_token_error(&api_reason))
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent2api_wasm_sdk::json;

    #[test]
    fn distinguishes_api_empty_errno_failure_and_redacts_secrets() {
        let secrets = ["SECRET_BDUSS_VALUE_123456"];

        let empty = inspect_api_result(Ok(json!({"errno": 0, "data": {"jsToken": null}})), &secrets);
        assert!(matches!(empty, Ok(ApiOutcome::Fallback(_))));
        if let Ok(ApiOutcome::Fallback(reason)) = empty {
            assert_eq!(reason, "凭证接口返回空 jsToken");
            let err = missing_token_error(&reason);
            assert_eq!(err.status, Some(502));
            assert_eq!(err.code.as_deref(), Some("kuku_activity_token_missing"));
            assert!(err.message.contains("凭证接口返回空 jsToken"));
            assert!(err.message.contains("活动页未找到可识别 jsToken"));
            assert_eq!(errors::safe_message(&err.message, &secrets), err.message);
        }

        let biz = inspect_api_result(Ok(json!({"errno": 12345})), &secrets);
        assert!(matches!(biz, Ok(ApiOutcome::Fallback(_))));
        if let Ok(ApiOutcome::Fallback(reason)) = biz {
            assert_eq!(reason, "凭证接口返回业务码 12345");
        }

        let net = inspect_api_result(
            Err(Error::http(504, "timeout with SECRET_BDUSS_VALUE_123456")),
            &secrets,
        );
        assert!(matches!(net, Ok(ApiOutcome::Fallback(_))));
        if let Ok(ApiOutcome::Fallback(reason)) = net {
            assert!(reason.contains("凭证接口请求失败"));
            assert!(!reason.contains("SECRET_BDUSS_VALUE_123456"));
            let page_err = page_fetch_error(
                &reason,
                Error::http(502, "page failed SECRET_BDUSS_VALUE_123456"),
                &secrets,
            );
            assert_eq!(page_err.status, Some(502));
            assert!(page_err.message.contains("活动页读取失败"));
            assert!(!page_err.message.contains("SECRET_BDUSS_VALUE_123456"));
        }

        let auth = inspect_api_result(Ok(json!({"errno": -6})), &secrets);
        assert!(auth.is_err());
        if let Err(err) = auth {
            assert_eq!(err.status, Some(401));
            assert_eq!(err.code.as_deref(), Some("kuku_auth"));
        }
    }
}
