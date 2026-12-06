//! Antigravity 官方 `agy` CLI / ACP 受控宿主能力（`antigravity.acp.v1`）SDK 封装。

use crate::{host, json, Result, Value};

pub const CAPABILITY: &str = "antigravity.acp.v1";

fn with_agy_path(mut params: Value, agy_path: Option<&str>) -> Value {
    if let Some(path) = agy_path.map(str::trim).filter(|s| !s.is_empty()) {
        params["agyPath"] = json!(path);
    }
    params
}

pub fn status(agy_path: Option<&str>) -> Result<Value> {
    host("agy.acp.status", with_agy_path(json!({}), agy_path))
}

pub fn install() -> Result<Value> {
    host("agy.acp.install", json!({}))
}

pub fn models(agy_path: Option<&str>) -> Result<Value> {
    host("agy.acp.models", with_agy_path(json!({}), agy_path))
}

pub fn usage(agy_path: Option<&str>) -> Result<Value> {
    host("agy.acp.usage", with_agy_path(json!({}), agy_path))
}

pub fn refresh(force: bool, agy_path: Option<&str>) -> Result<Value> {
    host(
        "agy.acp.refresh",
        with_agy_path(json!({ "force": force }), agy_path),
    )
}

pub fn verify_import(
    refresh_token: Option<&str>,
    native_token: Option<&str>,
    agy_path: Option<&str>,
) -> Result<Value> {
    let mut params = json!({});
    if let Some(token) = refresh_token.map(str::trim).filter(|s| !s.is_empty()) {
        params["refreshToken"] = json!(token);
    }
    if let Some(native) = native_token.map(str::trim).filter(|s| !s.is_empty()) {
        params["nativeToken"] = json!(native);
    }
    host("agy.acp.verify_import", with_agy_path(params, agy_path))
}

pub fn login_start(flow: &str, agy_path: Option<&str>) -> Result<Value> {
    host(
        "agy.acp.login.start",
        with_agy_path(json!({ "flow": flow }), agy_path),
    )
}

pub fn login_callback(flow: &str, input: &str) -> Result<Value> {
    host(
        "agy.acp.login.callback",
        json!({ "flow": flow, "input": input }),
    )
}

pub fn login_cancel(flow: &str) -> Result<()> {
    host("agy.acp.login.cancel", json!({ "flow": flow })).map(|_| ())
}

pub fn chat(
    model: &str,
    effort: Option<&str>,
    body: &Value,
    agy_path: Option<&str>,
    minimal_agent: bool,
) -> Result<Value> {
    let mut params = json!({
        "model": model,
        "body": body,
        "minimalAgent": minimal_agent,
    });
    if let Some(level) = effort.map(str::trim).filter(|s| !s.is_empty()) {
        params["effort"] = json!(level);
    }
    host("agy.acp.chat", with_agy_path(params, agy_path))
}
