//! 当前账号目录决定function/物理模型。401首帧前仅续一次；4001/4023/1005仅换同模型真实目录路由。
//! 已输出后绝不重放；流后半正式quota错误返回主机，冷却记账能力未接，不私改账号状态。

use super::{
    account, agentv3, client, credentials, device, endpoints, errors, events::Decoder, headers, models,
    payload, refresh,
    stream::{parse_session_usage, Output, SessionCacheUsage},
    util,
};
use agent2api_wasm_sdk::{self as sdk, http, json, state::Scope, Error, Result, Value};
use sha2::Digest;

const SHAPE_KEY: &str = "chat-device-shape";

#[derive(Clone, Copy, PartialEq, Eq)]
enum DeviceShapeMode {
    Default,
    Shaped,
    Rejected,
}

fn load_shape_mode(secret: &Value) -> DeviceShapeMode {
    let Ok(state) = sdk::state::get(Scope::Account, SHAPE_KEY, 1) else {
        return DeviceShapeMode::Default;
    };
    if !state.compatible || state.value["binding"] != credentials::binding(secret) {
        return DeviceShapeMode::Default;
    }
    match state.value["mode"].as_str() {
        Some("shaped") => DeviceShapeMode::Shaped,
        Some("rejected") => DeviceShapeMode::Rejected,
        _ => DeviceShapeMode::Default,
    }
}

fn save_shape_mode(secret: &Value, mode: &str) {
    if let Ok(old) = sdk::state::get(Scope::Account, SHAPE_KEY, 1) {
        if old.compatible {
            let _ = sdk::state::compare_exchange(
                Scope::Account,
                SHAPE_KEY,
                1,
                old.revision,
                json!({
                    "binding": credentials::binding(secret),
                    "mode": mode,
                }),
                0,
            );
        }
    }
}

struct HashWriter<'a>(&'a mut sha2::Sha256);

impl std::io::Write for HashWriter<'_> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.update(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn session(params: &Value, record: &Value) -> Result<String> {
    let raw = params["session"].as_str().unwrap_or("").trim();
    if raw.len() > 4096 {
        return Err(Error::http(400, "Trae 会话标识过长"));
    }
    let first = params["body"]["messages"]
        .as_array()
        .and_then(|messages| messages.iter().find(|message| message["role"] == "user"))
        .and_then(|message| message.get("content"));
    let caller = params["traeCaller"]
        .as_str()
        .filter(|value| value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .unwrap_or("host-local");
    let secret = credentials::parse(&record["secret"])?;
    let identity = if util::scalar(&secret["uid"]).is_empty() {
        util::digest(util::text(&secret, &["accessToken"]).as_bytes())
    } else {
        account::identity(&secret)
    };
    let mut hasher = sha2::Sha256::new();
    hasher.update(b"trae:");
    hasher.update(record["id"].as_str().unwrap_or("").as_bytes());
    hasher.update(b":");
    hasher.update(caller.as_bytes());
    hasher.update(b":");
    hasher.update(identity.as_bytes());
    hasher.update(b":");
    if !raw.is_empty() {
        hasher.update(b"session:");
        hasher.update(raw.as_bytes());
    } else if let Some(first) = first {
        hasher.update(b"message:");
        let _ = serde_json::to_writer(HashWriter(&mut hasher), first);
    } else {
        let fallback = util::uuid()?;
        hasher.update(fallback.as_bytes());
    }
    let mut bytes = hasher.finalize().to_vec();
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let digest = util::hex(&bytes[..16]);
    Ok(format!(
        "{}-{}-{}-{}-{}",
        &digest[..8],
        &digest[8..12],
        &digest[12..16],
        &digest[16..20],
        &digest[20..32]
    ))
}

const CACHE_BACKFILL_ATTEMPTS: usize = 2;
const CACHE_BACKFILL_BUDGET_MS: i64 = 1_500;
const CACHE_BACKFILL_RETRY_DELAY_MS: i64 = 250;

fn should_retry_session_usage_status(status: u16) -> bool {
    (500..600).contains(&status)
}

fn fetch_session_usage(
    secret: &Value,
    use_ide_client: bool,
    session_id: &str,
    expected_input: i64,
    expected_output: i64,
) -> Option<SessionCacheUsage> {
    if session_id.is_empty() || expected_input <= 0 || expected_output < 0 {
        return None;
    }
    let start = util::now().ok()?;
    let deadline = start.saturating_add(CACHE_BACKFILL_BUDGET_MS);
    let url = format!("{}{}", endpoints::AGENT, endpoints::SESSION_USAGE);
    let body = json!({ "session_id": session_id });
    for attempt in 0..CACHE_BACKFILL_ATTEMPTS {
        if attempt > 0 {
            let remaining = deadline.saturating_sub(util::now().ok()?);
            if remaining <= 0 {
                return None;
            }
            let wait = remaining.min(CACHE_BACKFILL_RETRY_DELAY_MS) as u64;
            if sdk::sleep(wait).is_err() {
                return None;
            }
        }
        let remaining = deadline.saturating_sub(util::now().ok()?);
        if remaining <= 0 {
            return None;
        }
        let Ok(req_headers) = headers::chat_with_client(secret, false, use_ide_client) else {
            return None;
        };
        let Ok(response) =
            http::open_timeout("POST", &url, req_headers, Some(&body), remaining as u64)
        else {
            continue;
        };
        if !(200..300).contains(&response.status) {
            if should_retry_session_usage_status(response.status) {
                continue;
            }
            return None;
        }
        let Ok(reply) = client::read(response) else {
            continue;
        };
        if errors::failed(&reply.body) {
            return None;
        }
        if let Some(candidate) = parse_session_usage(&reply.body, session_id) {
            if candidate.input_tokens == expected_input
                && candidate.output_tokens == expected_output
            {
                return Some(candidate);
            }
        }
    }
    None
}

fn consume(
    mut response: http::Response,
    output: &mut Output,
    secret: &Value,
    use_ide_client: bool,
) -> Result<()> {
    let mut decoder = Decoder::default();
    let mut backfill = |sid: &str, input: i64, output_tokens: i64| {
        fetch_session_usage(secret, use_ide_client, sid, input, output_tokens)
    };
    loop {
        let bytes = match response.read() {
            Ok(Some(bytes)) => bytes,
            Ok(None) => {
                for event in decoder.finish()? {
                    output.apply_with_backfill(event, &mut backfill)?;
                }
                break;
            }
            Err(error) => {
                output.fail(errors::transport(error))?;
                break;
            }
        };
        for event in decoder.push(&bytes)? {
            output.apply_with_backfill(event, &mut backfill)?;
            // 首内容前业务错误及时交给路由/续期；不消费错误后的正常文本。
            if !output.started && output.failure.is_some() {
                return output.end();
            }
            if output.terminal {
                return output.end();
            }
        }
    }
    output.end()
}

pub fn forward(mut params: Value) -> Result<()> {
    let mut record = refresh::ensure(false, None)?;
    let model = params["wire_model"]
        .as_str()
        .filter(|v| !v.trim().is_empty())
        .or_else(|| params["body"]["model"].as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    if model.is_empty() || model.len() > 512 || model.chars().any(char::is_control) {
        return Err(Error::http(400, "请明确指定 Trae 当前目录中的模型"));
    }
    let shown = params["body"]["model"]
        .as_str()
        .filter(|v| !v.is_empty())
        .unwrap_or(&model)
        .to_string();
    let mut renewed = false;
    let routes = match models::for_chat(&record, &model) {
        Ok(routes) => routes,
        Err(error) if error.code.as_deref() == Some("trae_session_expired") => {
            record = refresh::ensure(true, Some(&record["secret"]))?;
            renewed = true;
            models::for_chat(&record, &model)?
        }
        Err(error) => return Err(error),
    };
    let session = session(&params, &record)?;
    let raw_body = sdk::take_body(&mut params).unwrap_or(Value::Null);
    drop(params);
    if routes.is_empty() {
        return Err(Error::http(404, "Trae 没有可用的模型通道"));
    }
    let mut prepared = payload::Prepared::new(raw_body, &session)?;
    let mut last = Error::http(404, "Trae 没有可用的模型通道");
    for route in routes {
        let body = match prepared.for_route(&route) {
            Ok(body) => body,
            Err(error) if error.code.as_deref() == Some("trae_route_capability") => {
                last = error;
                continue;
            }
            Err(error) => return Err(error),
        };
        let mut try_shaped = false;
        let mut stored_4011: Option<Error> = None;
        let mut v3_tried = false;
        loop {
            let secret = credentials::parse(&record["secret"])?;
            account::unchanged(&record["secret"])?;
            let shape_mode = load_shape_mode(&secret);
            let derived = if device::is_old_shape(&secret) && shape_mode != DeviceShapeMode::Rejected
            {
                device::chat_device_secret(&secret)
            } else {
                None
            };
            let using_shaped =
                derived.is_some() && (try_shaped || shape_mode == DeviceShapeMode::Shaped);
            let active_secret = if using_shaped {
                derived.as_ref().unwrap_or(&secret)
            } else {
                &secret
            };
            let response = http::open(
                "POST",
                &format!("{}{}", endpoints::AGENT, endpoints::CHAT),
                headers::chat_with_client(active_secret, true, route.ide_client)?,
                Some(&body),
            )
            .map_err(errors::transport)?;
            let status = response.status;
            let json_response = response.headers["content-type"]
                .as_str()
                .unwrap_or("")
                .contains("application/json");
            let mut output = Output::new(&shown)?;
            let result = if !(200..300).contains(&status) || json_response {
                match client::read(response) {
                    Ok(reply) => Err(errors::upstream(status, &reply.body)),
                    Err(error) => Err(error),
                }
            } else {
                let result = consume(response, &mut output, active_secret, route.ide_client);
                match result {
                    Err(error) => {
                        output.fail(error)?;
                        output.end()
                    }
                    other => other,
                }
            };
            if let Err(error) = &result {
                if error.upstream_code == Some(4011) && !v3_tried {
                    v3_tried = true;
                    // Trae CN 自 2026-12-21 起对部分账号的 llm_utils_chat 一律回 4011：改问 agent-v3 任务通道。
                    // 该通道按登录设备的派生形态（15 位 deviceId + 64 位 machineId）判设备，与 chatDevice 一致。
                    let shaped = derived.as_ref().unwrap_or(&secret);
                    match agentv3::attempt(shaped, &route, &body, &session, &shown) {
                        Ok(()) => {
                            let _ = models::remember(&record["secret"], &model, &route);
                            return Ok(());
                        }
                        Err((true, error)) => return Err(error),
                        Err((false, error)) => {
                            last = error;
                            break;
                        }
                    }
                }
            }
            if output.started || output.observed_tools() {
                if using_shaped && shape_mode != DeviceShapeMode::Shaped {
                    save_shape_mode(&secret, "shaped");
                }
                if result.is_ok() {
                    let _ = models::remember(&record["secret"], &model, &route);
                }
                return result;
            }
            match result {
                Ok(()) => {
                    if using_shaped && shape_mode != DeviceShapeMode::Shaped {
                        save_shape_mode(&secret, "shaped");
                    }
                    let _ = models::remember(&record["secret"], &model, &route);
                    return Ok(());
                }
                Err(error)
                    if error.upstream_code == Some(4011)
                        && !using_shaped
                        && !try_shaped
                        && derived.is_some() =>
                {
                    // 旧 16 位/UUID 形态凭据遇到 4011：不改持久化凭据，切稳定 15/64 派生设备重试一次。
                    stored_4011 = Some(error);
                    try_shaped = true;
                }
                Err(error)
                    if using_shaped && error.code.as_deref() == Some("trae_session_expired") =>
                {
                    // 派生设备遇到 1001/鉴权拒绝：该令牌强绑定原设备，停止派生并恢复原始 4011。
                    save_shape_mode(&secret, "rejected");
                    return Err(stored_4011.unwrap_or(error));
                }
                Err(error) if error.code.as_deref() == Some("trae_session_expired") && !renewed => {
                    record = refresh::ensure(true, Some(&record["secret"]))?;
                    renewed = true;
                    try_shaped = false;
                    stored_4011 = None;
                    if !models::for_chat(&record, &model)?.contains(&route) {
                        return Err(Error::http(
                            409,
                            "Trae 续期后的模型通道已变化，请重新发送请求",
                        )
                        .with_code("local_precondition"));
                    }
                }
                Err(error) if errors::route_retry(&error, status) => {
                    last = error;
                    break;
                }
                Err(error) => return Err(error),
            }
        }
    }
    Err(last)
}

#[cfg(test)]
mod tests {
    use super::should_retry_session_usage_status;

    #[test]
    fn session_usage_only_retries_5xx_statuses() {
        for status in [400, 401, 403, 404, 429] {
            assert!(!should_retry_session_usage_status(status), "status={status} 不应重试");
        }
        for status in [500, 502, 503, 504] {
            assert!(should_retry_session_usage_status(status), "status={status} 应允许重试一次");
        }
    }
}
