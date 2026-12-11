//! TRAE 国际版请求头：对话三令牌头与美元用量查询头。

use super::{credentials, endpoints, util};
use agent2api_wasm_sdk::{self as sdk, json, Error, Result, Value};

pub fn platform() -> Result<&'static str> {
    match sdk::host("runtime.platform", json!({}))?.as_str() {
        Some("win") => Ok("windows"),
        Some("mac") => Ok("mac"),
        Some("linux") => Ok("linux"),
        Some("other") => Ok("other"),
        _ => Err(Error::http(503, "主程序未提供有效平台类型")),
    }
}

pub fn oauth(token: Option<&str>) -> Value {
    let mut value = json!({
        "accept": "application/json",
        "content-type": "application/json",
        "user-agent": format!("Trae/{}", endpoints::IDE_VERSION),
    });
    if let Some(token) = token {
        value["x-cloudide-token"] = json!(token);
    }
    value
}

pub fn chat(secret: &Value, stream: bool) -> Result<Value> {
    let token = credentials::token(secret)?;
    let request = util::uuid()?;
    let mut h = json!({
        "accept": if stream { "text/event-stream" } else { "application/json" },
        "content-type": "application/json",
        "user-agent": format!("Trae/{}", endpoints::IDE_VERSION),
        "authorization": format!("Cloud-IDE-JWT {token}"),
        "x-cloudide-token": token,
        "x-ide-token": token,
        "x-app-id": endpoints::APP_ID,
        "x-app-version": endpoints::IDE_VERSION,
        "x-ide-version": endpoints::IDE_VERSION,
        "x-ide-version-code": endpoints::VERSION_CODE,
        "x-app-version-code": endpoints::VERSION_CODE,
        "x-ide-version-type": "stable",
        "x-device-type": platform()?,
        "x-request-id": request,
        "x-trae-request-id": request,
        "x-plugin-channel": "icube-ai",
        "request-traffic-type": "prod"
    });
    for (field, header) in [
        ("uid", "x-uid"),
        ("machineId", "x-machine-id"),
        ("deviceId", "x-device-id"),
    ] {
        let value = util::header(&util::text(secret, &[field]), 480)?;
        if !value.is_empty() {
            h[header] = json!(value);
        }
    }
    Ok(h)
}

pub fn pay(secret: &Value, device: &str) -> Result<Value> {
    let token = credentials::token(secret)?;
    let request = util::uuid()?;
    let compact = request.replace('-', "");
    let trace = format!("00-{}-{}-01", util::random_hex(16)?, &compact[..16]);
    let region = if endpoints::is_us_region(secret) {
        "US"
    } else {
        "SG"
    };
    let mut h = json!({
        "content-type": "application/json",
        "accept": "*/*",
        "user-agent": "VSCode 1.107.1 (TRAE)",
        "x-user-region": region,
        "accept-language": "en-US",
        "package-type": "stable",
        "x-lgw-req-sdk-type": "3",
        "x-market-client-id": "VSCode 1.107.1",
        "x-device-type": platform()?,
        "x-app-version": endpoints::IDE_VERSION,
        "app-version": endpoints::IDE_VERSION,
        "x-request-id": request,
        "x-tt-trace-id": trace,
        "sec-fetch-dest": "empty",
        "sec-fetch-mode": "no-cors",
        "sec-fetch-site": "none",
        "authorization": format!("Cloud-IDE-JWT {token}"),
        "x-cloudide-token": token,
    });
    if !device.is_empty() {
        h["x-device-id"] = json!(util::header(device, 256)?);
    }
    Ok(h)
}
