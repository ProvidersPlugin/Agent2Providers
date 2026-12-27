//! 当前账号目录决定function/物理模型。401首帧前仅续一次；4001/4023/1005仅换同模型真实目录路由。
//! 首帧前遇到4011（含HTTP 403+4011）自动回退至加密 Agent v3 通道（create_agent_task），成功后记住 1 小时；
//! 含图片请求留在 llm_utils_chat；已输出首帧后绝不重放。

use super::{
    account, agent_v3, agent_v3_crypto,
    agent_v3_stream::{SdkSink, V3Stream},
    catalog::Route,
    client, credentials, device, endpoints, errors,
    events::Decoder,
    headers, models, payload, refresh,
    stream::{parse_session_usage, Output, SessionCacheUsage},
    util,
};
use agent2api_wasm_sdk::{self as sdk, http, json, state::Scope, Error, Result, Value};
use sha2::Digest;

const SHAPE_KEY: &str = "chat-device-shape";
const V3_PREFER_KEY: &str = "chat-agent-v3-prefer";
const V3_HOLD_MS: i64 = 60 * 60 * 1000;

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

fn is_v3_preferred_at(state_val: &Value, binding: &str, now_ms: i64) -> bool {
    if state_val["binding"].as_str() != Some(binding) {
        return false;
    }
    let Some(at) = state_val["at"].as_i64().filter(|at| *at > 0) else {
        return false;
    };
    (0..V3_HOLD_MS).contains(&now_ms.saturating_sub(at))
}

fn is_v3_preferred(secret: &Value) -> bool {
    let Ok(state) = sdk::state::get(Scope::Account, V3_PREFER_KEY, 1) else {
        return false;
    };
    if !state.compatible {
        return false;
    }
    let Ok(now_ms) = util::now() else {
        return false;
    };
    is_v3_preferred_at(&state.value, &credentials::binding(secret), now_ms)
}

fn save_v3_preferred(secret: &Value) {
    let Ok(now_ms) = util::now() else {
        return;
    };
    if let Ok(old) = sdk::state::get(Scope::Account, V3_PREFER_KEY, 1) {
        if old.compatible {
            let _ = sdk::state::compare_exchange(
                Scope::Account,
                V3_PREFER_KEY,
                1,
                old.revision,
                json!({
                    "binding": credentials::binding(secret),
                    "at": now_ms,
                }),
                0,
            );
        }
    }
}

fn clear_v3_preferred(secret: &Value) {
    if let Ok(old) = sdk::state::get(Scope::Account, V3_PREFER_KEY, 1) {
        if old.compatible {
            let _ = sdk::state::compare_exchange(
                Scope::Account,
                V3_PREFER_KEY,
                1,
                old.revision,
                json!({
                    "binding": credentials::binding(secret),
                    "at": 0,
                }),
                0,
            );
        }
    }
}

/// 判断 Agent v3 返回的错误是否属于“当前请求级拒绝”（如该模型不被 v3 支持、输入过长、内容策略），
/// 而非账号或通道失效（4011 / 401 / 429 / 5xx / 传输错误）。
fn is_request_level_v3_error(error: &Error) -> bool {
    if matches!(
        error.code.as_deref(),
        Some("trae_model_unavailable" | "trae_input_too_large" | "trae_content_blocked")
    ) {
        return true;
    }
    let Some(upstream) = error.upstream_code.filter(|c| *c != 0) else {
        return false;
    };
    if matches!(
        upstream,
        4011 | 4008 | 1005 | 9074 | 1001 | 401 | 20101 | 20401 | 20405
    ) {
        return false;
    }
    let status = error.status.unwrap_or(502);
    !matches!(status, 401 | 403 | 429) && status < 500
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

fn consume_v3(
    mut response: http::Response,
    stream: &mut V3Stream<'_, SdkSink>,
    secret: &Value,
    use_ide_client: bool,
) -> Result<()> {
    let mut backfill = |sid: &str, input: i64, output_tokens: i64| {
        fetch_session_usage(secret, use_ide_client, sid, input, output_tokens)
    };
    loop {
        match response.read() {
            Ok(Some(bytes)) => {
                stream.push(&bytes)?;
                if stream.should_stop_early() {
                    break;
                }
            }
            Ok(None) => break,
            Err(error) => {
                stream.fail(errors::transport(error))?;
                break;
            }
        }
    }
    stream.finish(&mut backfill)
}

enum V3Attempt {
    /// 已发送首帧或已成功完成，调用方必须直接返回该结果，严禁重放。
    Handled(Result<()>),
    /// 首帧未发出前失败，允许回退或保留诊断错误。
    PreStreamError { error: Error, request_level: bool },
    /// 请求无法通过 Agent v3 承载（如空消息或带图片）。
    Skipped,
}

#[allow(clippy::too_many_arguments)]
fn try_agent_v3(
    record: &mut Value,
    renewed: &mut bool,
    model: &str,
    shown: &str,
    session: &str,
    route: &Route,
    prepared: &payload::Prepared,
    record_prefer_on_success: bool,
) -> Result<V3Attempt> {
    loop {
        let secret = credentials::parse(&record["secret"])?;
        account::unchanged(&record["secret"])?;
        let shape_mode = load_shape_mode(&secret);
        let derived = if device::is_old_shape(&secret) && shape_mode != DeviceShapeMode::Rejected {
            device::chat_device_secret(&secret)
        } else {
            None
        };
        let using_shaped = derived.is_some();
        let active_secret = derived.as_ref().unwrap_or(&secret);

        let Some(task) = agent_v3::build_task_request(prepared, active_secret, route, session)?
        else {
            return Ok(V3Attempt::Skipped);
        };
        let agent_v3::TaskRequest {
            body,
            session_id,
            offered,
            declared,
        } = task;
        let plain =
            serde_json::to_vec(&body).map_err(|_| Error::http(500, "Trae 请求体序列化失败"))?;
        drop(body);
        let sealed = agent_v3_crypto::seal(&plain)?;
        drop(plain);
        let req_headers = agent_v3::v3_headers(active_secret, &sealed)?;
        let response = http::open_raw(
            "POST",
            &format!("{}{}", endpoints::AGENT, endpoints::AGENT_TASK),
            req_headers,
            Some(sealed.body.as_bytes()),
        )
        .map_err(errors::transport);
        drop(sealed);

        let response = match response {
            Ok(resp) => resp,
            Err(error) => {
                return Ok(V3Attempt::PreStreamError {
                    request_level: is_request_level_v3_error(&error),
                    error,
                });
            }
        };

        let status = response.status;
        let json_response = response.headers["content-type"]
            .as_str()
            .unwrap_or("")
            .contains("application/json");
        let mut started = false;
        let result = if !(200..300).contains(&status) || json_response {
            match client::read(response) {
                Ok(reply) => Err(errors::upstream(status, &reply.body)),
                Err(error) => Err(error),
            }
        } else {
            let mut stream = V3Stream::new(SdkSink, shown, &session_id, &declared, &offered)?;
            let res = consume_v3(response, &mut stream, active_secret, route.ide_client);
            started = stream.started;
            res
        };

        if started {
            if using_shaped && shape_mode != DeviceShapeMode::Shaped {
                save_shape_mode(&secret, "shaped");
            }
            if result.is_ok() {
                if record_prefer_on_success {
                    save_v3_preferred(&secret);
                }
                let _ = models::remember(&record["secret"], model, route);
            }
            return Ok(V3Attempt::Handled(result));
        }

        match result {
            Ok(()) => {
                if using_shaped && shape_mode != DeviceShapeMode::Shaped {
                    save_shape_mode(&secret, "shaped");
                }
                if record_prefer_on_success {
                    save_v3_preferred(&secret);
                }
                let _ = models::remember(&record["secret"], model, route);
                return Ok(V3Attempt::Handled(Ok(())));
            }
            Err(error)
                if using_shaped && error.code.as_deref() == Some("trae_session_expired") =>
            {
                // 派生设备触发 1001 鉴权拒绝：该令牌强绑定原设备，停用派生并立即用原设备重试一次。
                save_shape_mode(&secret, "rejected");
            }
            Err(error) if error.code.as_deref() == Some("trae_session_expired") && !*renewed => {
                *record = refresh::ensure(true, Some(&record["secret"]))?;
                *renewed = true;
            }
            Err(error) => {
                return Ok(V3Attempt::PreStreamError {
                    request_level: is_request_level_v3_error(&error),
                    error,
                });
            }
        }
    }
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
    let v3_eligible = !prepared.has_images();
    let v3_route = routes[0].clone();
    let mut tried_v3 = false;
    let mut v3_pre_error: Option<(Error, bool)> = None;

    if v3_eligible {
        let secret = credentials::parse(&record["secret"])?;
        if is_v3_preferred(&secret) {
            tried_v3 = true;
            match try_agent_v3(
                &mut record,
                &mut renewed,
                &model,
                &shown,
                &session,
                &v3_route,
                &prepared,
                false,
            )? {
                V3Attempt::Handled(result) => return result,
                V3Attempt::Skipped => {}
                V3Attempt::PreStreamError {
                    error,
                    request_level,
                } => {
                    if matches!(
                        error.code.as_deref(),
                        Some("aborted" | "trae_session_expired")
                    ) {
                        return Err(error);
                    }
                    if !request_level {
                        if let Ok(latest) = credentials::parse(&record["secret"]) {
                            clear_v3_preferred(&latest);
                        }
                    }
                    v3_pre_error = Some((error, request_level));
                }
            }
        }
    }

    let mut last = Error::http(404, "Trae 没有可用的模型通道");
    'routes: for route in &routes {
        let body = match prepared.for_route(route) {
            Ok(body) => body,
            Err(error) if error.code.as_deref() == Some("trae_route_capability") => {
                last = error;
                continue;
            }
            Err(error) => return Err(error),
        };
        let mut try_shaped = false;
        let mut stored_4011: Option<Error> = None;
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
                Some(body),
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
            if output.started || output.observed_tools() {
                if using_shaped && shape_mode != DeviceShapeMode::Shaped {
                    save_shape_mode(&secret, "shaped");
                }
                if result.is_ok() {
                    let _ = models::remember(&record["secret"], &model, route);
                }
                return result;
            }
            match result {
                Ok(()) => {
                    if using_shaped && shape_mode != DeviceShapeMode::Shaped {
                        save_shape_mode(&secret, "shaped");
                    }
                    let _ = models::remember(&record["secret"], &model, route);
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
                    // 派生设备遇到 1001/鉴权拒绝：该令牌强绑定原设备，停止派生并恢复原始 4011，
                    // 跳出旧通道以便进一步尝试原设备走 Agent v3。
                    save_shape_mode(&secret, "rejected");
                    last = stored_4011.unwrap_or(error);
                    break 'routes;
                }
                Err(error) if error.code.as_deref() == Some("trae_session_expired") && !renewed => {
                    record = refresh::ensure(true, Some(&record["secret"]))?;
                    renewed = true;
                    try_shaped = false;
                    stored_4011 = None;
                    if !models::for_chat(&record, &model)?.contains(route) {
                        return Err(Error::http(
                            409,
                            "Trae 续期后的模型通道已变化，请重新发送请求",
                        )
                        .with_code("local_precondition"));
                    }
                }
                Err(error) if error.upstream_code == Some(4011) => {
                    last = error;
                    break 'routes;
                }
                Err(error) if errors::route_retry(&error, status) => {
                    last = error;
                    break;
                }
                Err(error) => return Err(error),
            }
        }
    }

    if last.upstream_code == Some(4011) && v3_eligible && !tried_v3 {
        match try_agent_v3(
            &mut record,
            &mut renewed,
            &model,
            &shown,
            &session,
            &v3_route,
            &prepared,
            true,
        )? {
            V3Attempt::Handled(result) => return result,
            V3Attempt::Skipped => {}
            V3Attempt::PreStreamError {
                error,
                request_level,
            } => {
                if request_level
                    || error.code.as_deref() == Some("aborted")
                    || (error.status == Some(403) && error.upstream_code == Some(4011))
                {
                    return Err(error);
                }
            }
        }
    }

    if last.upstream_code == Some(4011) {
        if let Some((v3_error, true)) = v3_pre_error {
            return Err(v3_error);
        }
    }

    Err(last)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_usage_only_retries_5xx_statuses() {
        for status in [400, 401, 403, 404, 429] {
            assert!(
                !should_retry_session_usage_status(status),
                "status={status} 不应重试"
            );
        }
        for status in [500, 502, 503, 504] {
            assert!(
                should_retry_session_usage_status(status),
                "status={status} 应允许重试一次"
            );
        }
    }

    #[test]
    fn v3_preference_window_enforces_binding_and_one_hour_ttl() {
        let now = 1_766_724_000_000_i64;
        let state = json!({ "binding": "bind-a", "at": now - 10_000 });
        assert!(is_v3_preferred_at(&state, "bind-a", now));
        assert!(!is_v3_preferred_at(&state, "bind-b", now));
        assert!(!is_v3_preferred_at(&state, "bind-a", now + V3_HOLD_MS));
        assert!(!is_v3_preferred_at(
            &json!({ "binding": "bind-a", "at": 0 }),
            "bind-a",
            now
        ));
    }

    #[test]
    fn classifies_request_level_vs_channel_level_v3_errors() {
        let model_4001 = errors::upstream(200, &json!({ "code": 4001 }));
        assert!(is_request_level_v3_error(&model_4001));

        let too_large = errors::upstream(413, &json!({ "message": "context length exceeded" }));
        assert!(is_request_level_v3_error(&too_large));

        let blocked = errors::upstream(403, &json!({ "providerCode": "trae_content_blocked" }));
        assert!(is_request_level_v3_error(&blocked));

        let rate_4011 = errors::upstream(200, &json!({ "code": 4011 }));
        assert!(!is_request_level_v3_error(&rate_4011));

        let rejected_403 = errors::upstream(
            403,
            &json!({ "code": 4011, "message": "access_rejected [U002]" }),
        );
        assert!(!is_request_level_v3_error(&rejected_403));

        let quota_4008 = errors::upstream(200, &json!({ "code": 4008 }));
        assert!(!is_request_level_v3_error(&quota_4008));

        let expired = errors::expired();
        assert!(!is_request_level_v3_error(&expired));

        let server_502 = errors::upstream(502, &Value::Null);
        assert!(!is_request_level_v3_error(&server_502));
    }
}
