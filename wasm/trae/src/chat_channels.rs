//! Trae CN 通道状态、缓存用量回填、本轮图片预上传与加密 v5 / v3 通道执行。

use std::collections::HashMap;

use agent2api_wasm_sdk::{self as sdk, http, json, state::Scope, Error, Result, Value};

use super::{
    account, agent_v3, agent_v3_crypto,
    agent_v3_stream::{SdkSink, V3Stream},
    catalog::Route,
    client, credentials, device, endpoints, errors, headers, media, models, payload, refresh,
    stream::{parse_session_usage, session_cache_matches, SessionCacheUsage},
    util, v5,
    v5_stream::{HttpChunkReader, SdkV5Opener, V5Runner},
};

const SHAPE_KEY: &str = "chat-device-shape";
const V3_PREFER_KEY: &str = "chat-agent-v3-prefer";
const V3_HOLD_MS: i64 = 60 * 60 * 1000;
const CACHE_BACKFILL_ATTEMPTS: usize = 10;
const CACHE_BACKFILL_BUDGET_MS: i64 = 4_000;
const CACHE_BACKFILL_SINGLE_TIMEOUT_MS: i64 = 2_000;
const CACHE_BACKFILL_RETRY_DELAY_MS: i64 = 250;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum DeviceShapeMode {
    Default,
    Shaped,
    Rejected,
}

pub enum ChannelAttempt {
    /// 已发送首帧或已成功完成，调用方必须直接返回该结果，严禁重放。
    Handled(Result<()>),
    /// 上游明确不存在该通道端点（如 HTTP 404 且非模型路由业务错误），允许按兼容规则回退旧通道。
    EndpointNotFound(Error),
    /// 首帧未发出前失败，允许按规则回退或保留诊断错误。
    PreStreamError { error: Error, request_level: bool },
    /// 请求无法由该通道承载（如包含无法上传的外链图片或空消息）。
    Skipped,
}

pub enum V5Next {
    /// 已处理或收到 v5 明确失败，直接返回结果，不再回退已被封严的旧通道/v3 通道。
    Return(Result<()>),
    /// 允许进入旧通道兜底（仅 `Skipped` 如外链图片，或 `EndpointNotFound` 如上游无 v5 端点）。
    Fallback(Option<Error>),
}

/// 判定 v5 上游 HTTP 响应是否属于“端点不存在”（仅 HTTP 404 且不含模型路由业务码 4001/4023）。
pub fn is_v5_endpoint_not_found(status: u16, body: &Value) -> bool {
    status == 404 && !matches!(errors::code(body), Some(4001 | 4023))
}

/// 决定 v5 主通道结束后的下一步：除 `Skipped` 与 `EndpointNotFound` 外一律直接透出真实结果。
pub fn resolve_v5_attempt(attempt: ChannelAttempt) -> V5Next {
    match attempt {
        ChannelAttempt::Handled(result) => V5Next::Return(result),
        ChannelAttempt::Skipped => V5Next::Fallback(None),
        ChannelAttempt::EndpointNotFound(error) => V5Next::Fallback(Some(error)),
        ChannelAttempt::PreStreamError { error, .. } => V5Next::Return(Err(error)),
    }
}

pub fn load_shape_mode(secret: &Value) -> DeviceShapeMode {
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

pub fn save_shape_mode(secret: &Value, mode: &str) {
    if let Ok(old) = sdk::state::get(Scope::Account, SHAPE_KEY, 1) {
        if old.compatible {
            let _ = sdk::state::compare_exchange(
                Scope::Account,
                SHAPE_KEY,
                1,
                old.revision,
                json!({ "binding": credentials::binding(secret), "mode": mode }),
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

pub fn is_v3_preferred(secret: &Value) -> bool {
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

pub fn save_v3_preferred(secret: &Value) {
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
                json!({ "binding": credentials::binding(secret), "at": now_ms }),
                0,
            );
        }
    }
}

pub fn clear_v3_preferred(secret: &Value) {
    if let Ok(old) = sdk::state::get(Scope::Account, V3_PREFER_KEY, 1) {
        if old.compatible {
            let _ = sdk::state::compare_exchange(
                Scope::Account,
                V3_PREFER_KEY,
                1,
                old.revision,
                json!({ "binding": credentials::binding(secret), "at": 0 }),
                0,
            );
        }
    }
}

pub fn is_request_level_error(error: &Error) -> bool {
    if matches!(
        error.code.as_deref(),
        Some(
            "trae_model_unavailable"
                | "trae_input_too_large"
                | "trae_content_blocked"
                | "trae_route_capability"
                | "trae_v5_stall"
                | "trae_v5_event_too_large"
        )
    ) {
        return true;
    }
    let Some(upstream) = error.upstream_code.filter(|c| *c != 0) else {
        return false;
    };
    if matches!(
        upstream,
        4011 | 4008 | 1005 | 9074 | 1001 | 401 | 20101 | 20401 | 20405 | 5900000
    ) {
        return false;
    }
    let status = error.status.unwrap_or(502);
    !matches!(status, 401 | 403 | 429) && status < 500
}

#[cfg(test)]
pub fn order_v5_routes(routes: &[Route]) -> Vec<Route> {
    order_v5_routes_for(routes, false)
}

/// 编排 v5 候选路由：
/// - 已有 `solo_agent` 路由始终最优先；
/// - 当客户端携带工具定义且目录里只有 `chat_v3` 等非 `solo_agent` 路由时，在队首合成一条 `solo_agent` 优先路由
///   （避开 `chat_v3` 在 v5 下把工具调用以 DSML 原文输出到正文的问题），同时保留原路由作为 4001/4023/5900000 兜底。
pub fn order_v5_routes_for(routes: &[Route], has_tools: bool) -> Vec<Route> {
    let mut out = Vec::with_capacity(routes.len() + usize::from(has_tools));
    for route in routes {
        if route.function == "solo_agent" {
            out.push(route.clone());
        }
    }
    if has_tools && out.is_empty() {
        if let Some(first) = routes.first() {
            let mut solo = first.clone();
            solo.function = "solo_agent".to_string();
            out.push(solo);
        }
    }
    for route in routes {
        if route.function != "solo_agent" {
            out.push(route.clone());
        }
    }
    out
}

fn should_retry_session_usage_status(status: u16) -> bool {
    (500..600).contains(&status)
}

pub fn fetch_session_usage_on(
    origin: &str,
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
    let url = format!("{origin}{}", endpoints::SESSION_USAGE);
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
        let req_timeout = remaining.min(CACHE_BACKFILL_SINGLE_TIMEOUT_MS) as u64;
        let Ok(response) =
            http::open_timeout("POST", &url, req_headers, Some(&body), req_timeout)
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
            if session_cache_matches(&candidate, expected_input, expected_output) {
                return Some(candidate);
            }
        }
    }
    None
}

#[derive(Debug, PartialEq, Eq)]
enum UploadErrorAction {
    FallbackShape,
    RefreshToken,
    ReturnError,
}

fn decide_upload_error(
    err: &Error,
    using_shaped: bool,
    shape_fallback_used: bool,
    renewed: bool,
) -> UploadErrorAction {
    let code = err.code.as_deref();
    if code == Some("aborted") {
        return UploadErrorAction::ReturnError;
    }
    let shape_rejected = code == Some("trae_session_expired")
        || code == Some("trae_device_rejected")
        || matches!(err.upstream_code, Some(20401 | 20405));
    if using_shaped && !shape_fallback_used && shape_rejected {
        return UploadErrorAction::FallbackShape;
    }
    if code == Some("trae_session_expired") && !renewed {
        return UploadErrorAction::RefreshToken;
    }
    UploadErrorAction::ReturnError
}

#[allow(clippy::too_many_arguments)]
fn run_image_upload_loop(
    record: &mut Value,
    renewed: &mut bool,
    images: &[media::InlineImage],
    cache: &mut Option<Option<HashMap<String, String>>>,
    mut load_attempt: impl FnMut(&Value, bool) -> Result<(Value, Option<Value>)>,
    mut upload: impl FnMut(&Value, &[media::InlineImage]) -> Result<HashMap<String, String>>,
    mut save_rejected: impl FnMut(&Value),
    mut refresh_record: impl FnMut(&Value) -> Result<Value>,
) -> Result<Option<HashMap<String, String>>> {
    let mut shape_fallback_used = false;
    loop {
        let (secret, derived) = load_attempt(&record["secret"], shape_fallback_used)?;
        let using_shaped = derived.is_some();
        let active_secret = derived.as_ref().unwrap_or(&secret);
        match upload(active_secret, images) {
            Ok(map) => {
                *cache = Some(Some(map.clone()));
                return Ok(Some(map));
            }
            Err(err) => match decide_upload_error(&err, using_shaped, shape_fallback_used, *renewed)
            {
                UploadErrorAction::FallbackShape => {
                    shape_fallback_used = true;
                    save_rejected(&secret);
                }
                UploadErrorAction::RefreshToken => {
                    *record = refresh_record(&record["secret"])?;
                    *renewed = true;
                }
                UploadErrorAction::ReturnError => return Err(err),
            },
        }
    }
}

pub fn prepare_uploaded_images(
    prepared: &payload::Prepared,
    record: &mut Value,
    renewed: &mut bool,
    cache: &mut Option<Option<HashMap<String, String>>>,
) -> Result<Option<HashMap<String, String>>> {
    if let Some(cached) = cache {
        return Ok(cached.clone());
    }
    if !prepared.has_images() {
        let empty = HashMap::new();
        *cache = Some(Some(empty.clone()));
        return Ok(Some(empty));
    }
    let Some(flat) = media::flatten_messages(prepared.messages(), true) else {
        *cache = Some(None);
        return Ok(None);
    };
    if flat.has_unuploadable {
        *cache = Some(None);
        return Ok(None);
    }
    if flat.images.is_empty() {
        let empty = HashMap::new();
        *cache = Some(Some(empty.clone()));
        return Ok(Some(empty));
    }
    run_image_upload_loop(
        record,
        renewed,
        &flat.images,
        cache,
        |raw_secret, shape_fallback_used| {
            let secret = credentials::parse(raw_secret)?;
            account::unchanged(raw_secret)?;
            let shape_mode = load_shape_mode(&secret);
            let derived = if !shape_fallback_used
                && device::is_old_shape(&secret)
                && shape_mode != DeviceShapeMode::Rejected
            {
                device::chat_device_secret(&secret)
            } else {
                None
            };
            Ok((secret, derived))
        },
        media::upload_images,
        |secret| save_shape_mode(secret, "rejected"),
        |raw_secret| refresh::ensure(true, Some(raw_secret)),
    )
}

#[allow(clippy::too_many_arguments)]
pub fn try_agent_v5(
    record: &mut Value,
    renewed: &mut bool,
    model: &str,
    shown: &str,
    routes: &[Route],
    prepared: &payload::Prepared,
    uploaded_images: &HashMap<String, String>,
) -> Result<ChannelAttempt> {
    let has_tools = !agent_v3::offered_tools(prepared.tools(), prepared.tool_choice()).is_empty();
    let mut ordered = order_v5_routes_for(routes, has_tools);
    let mut last_error: Option<(Error, bool)> = None;
    let mut tried_solo_agent = false;
    let mut tried_solo_agent_remote = ordered.iter().any(|r| r.function == "solo_agent_remote");
    let mut idx = 0usize;

    while idx < ordered.len() {
        let route = ordered[idx].clone();
        idx += 1;
        if route.function == "solo_agent" {
            tried_solo_agent = true;
        }
        if prepared.has_images() && route.supports_images == Some(false) {
            last_error = Some((
                errors::upstream(
                    400,
                    &json!({
                        "providerCode": "trae_route_capability",
                        "message": "Trae 当前账号目录明确此模型不支持图片，请选择支持图片的模型"
                    }),
                ),
                true,
            ));
            continue;
        }
        loop {
            let secret = credentials::parse(&record["secret"])?;
            account::unchanged(&record["secret"])?;
            let shape_mode = load_shape_mode(&secret);
            let derived =
                if device::is_old_shape(&secret) && shape_mode != DeviceShapeMode::Rejected {
                    device::chat_device_secret(&secret)
                } else {
                    None
                };
            let using_shaped = derived.is_some();
            let active_secret = derived.as_ref().unwrap_or(&secret);

            let Some(req) = v5::build_v5_request(prepared, active_secret, &route, uploaded_images)?
            else {
                return Ok(ChannelAttempt::Skipped);
            };
            let v5::V5Request {
                body,
                user_message_id,
                offered,
                declared,
                continuation,
            } = req;
            let plain = serde_json::to_vec(&body)
                .map_err(|_| Error::http(500, "Trae v5 请求体序列化失败"))?;
            drop(body);
            let sealed = agent_v3_crypto::seal(&plain)?;
            drop(plain);
            let req_headers = v5::v5_headers(active_secret, &sealed)?;
            let response = http::open_raw(
                "POST",
                &format!("{}{}", endpoints::BILLING, endpoints::AGENT_V5),
                req_headers,
                Some(sealed.body.as_bytes()),
            )
            .map_err(errors::transport);
            drop(sealed);

            let response = match response {
                Ok(resp) => resp,
                Err(error) => {
                    return Ok(ChannelAttempt::PreStreamError {
                        request_level: is_request_level_error(&error),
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
            let result = if status == 404 {
                let body = client::read(response)
                    .map(|reply| reply.body)
                    .unwrap_or(Value::Null);
                let err = errors::upstream_on("v5", status, &body);
                if is_v5_endpoint_not_found(status, &body) {
                    return Ok(ChannelAttempt::EndpointNotFound(err));
                }
                Err(err)
            } else if !(200..300).contains(&status) || json_response {
                match client::read(response) {
                    Ok(reply) => Err(errors::upstream_on("v5", status, &reply.body)),
                    Err(error) => Err(error),
                }
            } else {
                let mut runner = V5Runner::new(
                    SdkSink,
                    shown,
                    &user_message_id,
                    &declared,
                    &offered,
                    &continuation,
                )?;
                let mut opener = SdkV5Opener { secret: active_secret };
                let res = runner.run(
                    HttpChunkReader(response),
                    &mut opener,
                    |sid, input, output| {
                        fetch_session_usage_on(
                            endpoints::BILLING,
                            active_secret,
                            route.ide_client,
                            sid,
                            input,
                            output,
                        )
                    },
                );
                started = runner.started;
                res
            };

            if started {
                if using_shaped && shape_mode != DeviceShapeMode::Shaped {
                    save_shape_mode(&secret, "shaped");
                }
                if result.is_ok() {
                    let _ = models::remember(&record["secret"], model, &route);
                }
                return Ok(ChannelAttempt::Handled(result));
            }

            match result {
                Ok(()) => {
                    if using_shaped && shape_mode != DeviceShapeMode::Shaped {
                        save_shape_mode(&secret, "shaped");
                    }
                    let _ = models::remember(&record["secret"], model, &route);
                    return Ok(ChannelAttempt::Handled(Ok(())));
                }
                Err(error)
                    if using_shaped && error.code.as_deref() == Some("trae_session_expired") =>
                {
                    save_shape_mode(&secret, "rejected");
                }
                Err(error) if error.code.as_deref() == Some("trae_session_expired") && !*renewed => {
                    *record = refresh::ensure(true, Some(&record["secret"]))?;
                    *renewed = true;
                }
                // 普通 `chat_v3`（约 100k 上限）触发 4026 时，自动补试一次窗口更大的 `solo_agent`（约 168k）。
                Err(error) if error.upstream_code == Some(4026) && !tried_solo_agent => {
                    let mut solo = route.clone();
                    solo.function = "solo_agent".to_string();
                    ordered.insert(idx, solo);
                    last_error = Some((error, true));
                    break;
                }
                Err(error) if matches!(error.upstream_code, Some(5900000 | 4001 | 4023)) => {
                    let request_level = is_request_level_error(&error);
                    if error.upstream_code == Some(5900000)
                        && idx == ordered.len()
                        && !tried_solo_agent_remote
                    {
                        let mut remote = route.clone();
                        remote.function = "solo_agent_remote".to_string();
                        ordered.push(remote);
                        tried_solo_agent_remote = true;
                    }
                    last_error = Some((error, request_level));
                    break;
                }
                Err(error) => {
                    return Ok(ChannelAttempt::PreStreamError {
                        request_level: is_request_level_error(&error),
                        error,
                    });
                }
            }
        }
    }

    match last_error {
        Some((error, request_level)) => Ok(ChannelAttempt::PreStreamError { error, request_level }),
        None => Ok(ChannelAttempt::Skipped),
    }
}

fn consume_v3(
    mut response: http::Response,
    stream: &mut V3Stream<'_, SdkSink>,
    secret: &Value,
    use_ide_client: bool,
) -> Result<()> {
    let mut backfill = |sid: &str, input: i64, output_tokens: i64| {
        fetch_session_usage_on(
            endpoints::BILLING,
            secret,
            use_ide_client,
            sid,
            input,
            output_tokens,
        )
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

#[allow(clippy::too_many_arguments)]
pub fn try_agent_v3(
    record: &mut Value,
    renewed: &mut bool,
    model: &str,
    shown: &str,
    session: &str,
    route: &Route,
    prepared: &payload::Prepared,
    uploaded_images: &HashMap<String, String>,
    record_prefer_on_success: bool,
) -> Result<ChannelAttempt> {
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

        let Some(task) =
            agent_v3::build_task_request(prepared, active_secret, route, session, uploaded_images)?
        else {
            return Ok(ChannelAttempt::Skipped);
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
                return Ok(ChannelAttempt::PreStreamError {
                    request_level: is_request_level_error(&error),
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
                Ok(reply) => Err(errors::upstream_on("v3", status, &reply.body)),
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
            return Ok(ChannelAttempt::Handled(result));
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
                return Ok(ChannelAttempt::Handled(Ok(())));
            }
            Err(error)
                if using_shaped && error.code.as_deref() == Some("trae_session_expired") =>
            {
                save_shape_mode(&secret, "rejected");
            }
            Err(error) if error.code.as_deref() == Some("trae_session_expired") && !*renewed => {
                *record = refresh::ensure(true, Some(&record["secret"]))?;
                *renewed = true;
            }
            Err(error) => {
                return Ok(ChannelAttempt::PreStreamError {
                    request_level: is_request_level_error(&error),
                    error,
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_usage_only_retries_5xx_statuses() {
        for status in [400, 401, 403, 404, 429] {
            assert!(!should_retry_session_usage_status(status));
        }
        for status in [500, 502, 503, 504] {
            assert!(should_retry_session_usage_status(status));
        }
    }

    #[test]
    fn v3_preference_window_enforces_binding_and_one_hour_ttl() {
        let now = 1_766_724_000_000_i64;
        let state = json!({ "binding": "bind-a", "at": now - 10_000 });
        assert!(is_v3_preferred_at(&state, "bind-a", now));
        assert!(!is_v3_preferred_at(&state, "bind-b", now));
        assert!(!is_v3_preferred_at(&state, "bind-a", now + V3_HOLD_MS));
        assert!(!is_v3_preferred_at(&json!({ "binding": "bind-a", "at": 0 }), "bind-a", now));
    }

    #[test]
    fn classifies_request_level_vs_channel_level_errors() {
        assert!(is_request_level_error(&errors::upstream(200, &json!({ "code": 4001 }))));
        let too_large = errors::upstream(200, &json!({ "code": 4026 }));
        assert_eq!(too_large.code.as_deref(), Some("trae_input_too_large"));
        assert!(is_request_level_error(&too_large));
        assert!(is_request_level_error(&errors::upstream(400, &json!({ "providerCode": "trae_v5_stall" }))));
        assert!(is_request_level_error(
            &Error::http(502, "too large").with_code("trae_v5_event_too_large")
        ));
        assert!(is_request_level_error(&errors::upstream(403, &json!({ "providerCode": "trae_content_blocked" }))));
        assert!(!is_request_level_error(&errors::upstream(500, &json!({ "code": 5900000 }))));
        assert!(!is_request_level_error(&errors::upstream(200, &json!({ "code": 4011 }))));
        assert!(!is_request_level_error(&errors::upstream(403, &json!({ "code": 4011, "message": "access_rejected [U002]" }))));
        assert!(!is_request_level_error(&errors::upstream(200, &json!({ "code": 4008 }))));
        assert!(!is_request_level_error(&errors::expired()));
        assert!(!is_request_level_error(&errors::upstream(502, &Value::Null)));
    }

    #[test]
    fn orders_solo_agent_first_for_v5_routes() {
        let make = |f: &str| Route {
            config_name: "glm-5.3".into(),
            function: f.into(),
            model_name: None,
            max_tokens: None,
            max_window: None,
            supports_images: Some(true),
            reasoning: vec![],
            ide_client: false,
        };
        let ordered = order_v5_routes(&[make("chat_v3"), make("solo_agent"), make("solo_work_lite")]);
        let names: Vec<&str> = ordered.iter().map(|r| r.function.as_str()).collect();
        assert_eq!(names, vec!["solo_agent", "chat_v3", "solo_work_lite"]);

        let with_tools = order_v5_routes_for(&[make("chat_v3")], true);
        let tool_names: Vec<&str> = with_tools.iter().map(|r| r.function.as_str()).collect();
        assert_eq!(tool_names, vec!["solo_agent", "chat_v3"]);
    }

    #[test]
    fn v5_endpoint_not_found_distinguishes_http_404_from_route_codes() {
        assert!(is_v5_endpoint_not_found(404, &Value::Null));
        assert!(is_v5_endpoint_not_found(404, &json!({ "message": "not found" })));
        assert!(!is_v5_endpoint_not_found(404, &json!({ "code": 4001 })));
        assert!(!is_v5_endpoint_not_found(404, &json!({ "code": 4023 })));
        assert!(!is_v5_endpoint_not_found(500, &json!({ "code": 5900000 })));
        assert!(!is_v5_endpoint_not_found(403, &json!({ "code": 4011 })));
    }

    #[test]
    fn v5_only_falls_back_on_skipped_or_endpoint_not_found() {
        assert!(matches!(resolve_v5_attempt(ChannelAttempt::Handled(Ok(()))), V5Next::Return(Ok(()))));
        assert!(matches!(resolve_v5_attempt(ChannelAttempt::Skipped), V5Next::Fallback(None)));
        match resolve_v5_attempt(ChannelAttempt::EndpointNotFound(errors::upstream(404, &Value::Null))) {
            V5Next::Fallback(Some(err)) => assert_eq!(err.status, Some(404)),
            _ => panic!("expected Fallback(Some(404))"),
        }
        let cases = [
            (errors::upstream(500, &json!({ "code": 5900000 })), Some(500), Some(5900000), None),
            (errors::upstream(403, &json!({ "code": 4011, "message": "access_rejected [U002]" })), Some(403), Some(4011), Some("trae_access_rejected")),
            (errors::transport(Error::http(502, "connect")), Some(502), None, Some("trae_transport")),
            (errors::transport(Error::http(504, "timeout").with_code("timeout")), Some(504), None, Some("timeout")),
            (Error::http(502, "interrupted").with_code("trae_missing_terminal"), Some(502), None, Some("trae_missing_terminal")),
            (errors::upstream(200, &json!({ "code": 4026 })), Some(413), Some(4026), Some("trae_input_too_large")),
        ];
        for (input, status, upstream_code, code) in cases {
            match resolve_v5_attempt(ChannelAttempt::PreStreamError { error: input, request_level: false }) {
                V5Next::Return(Err(err)) => {
                    assert_eq!(err.status, status);
                    if upstream_code.is_some() {
                        assert_eq!(err.upstream_code, upstream_code);
                    }
                    if code.is_some() {
                        assert_eq!(err.code.as_deref(), code);
                    }
                }
                _ => panic!("expected Return(Err) without fallback"),
            }
        }
    }

    #[test]
    fn inline_image_upload_errors_never_fallback_to_legacy() {
        let aborted = Error::http(499, "cancel").with_code("aborted");
        assert_eq!(decide_upload_error(&aborted, true, false, false), UploadErrorAction::ReturnError);
        let upload_4011 = errors::upload_apply_failed(403, &json!({ "code": 4011 }));
        assert_eq!(decide_upload_error(&upload_4011, true, false, false), UploadErrorAction::ReturnError);
        let timed_out = Error::http(504, "timeout").with_code("timeout");
        assert_eq!(decide_upload_error(&timed_out, false, false, false), UploadErrorAction::ReturnError);

        let expired = errors::expired();
        assert_eq!(decide_upload_error(&expired, true, false, false), UploadErrorAction::FallbackShape);
        assert_eq!(decide_upload_error(&expired, true, true, false), UploadErrorAction::RefreshToken);
        assert_eq!(decide_upload_error(&expired, false, false, false), UploadErrorAction::RefreshToken);
        assert_eq!(decide_upload_error(&expired, false, false, true), UploadErrorAction::ReturnError);
        let device_20401 = errors::upload_apply_failed(403, &json!({ "code": 20401 }));
        assert_eq!(decide_upload_error(&device_20401, true, false, false), UploadErrorAction::FallbackShape);
        assert_eq!(decide_upload_error(&device_20401, false, false, false), UploadErrorAction::ReturnError);

        // 上传失败直接返回 Err 且不将 cache 写成 Some(None)。
        let mut record = json!({ "secret": { "uid": "u1" } });
        let mut renewed = false;
        let mut cache = None;
        let err = run_image_upload_loop(
            &mut record,
            &mut renewed,
            &[],
            &mut cache,
            |secret, _| Ok((secret.clone(), None)),
            |_, _| Err(errors::upload_apply_failed(403, &json!({ "code": 4011 }))),
            |_| panic!("must not save rejected"),
            |_| panic!("must not refresh"),
        )
        .unwrap_err();
        assert_eq!(err.code.as_deref(), Some("trae_image_upload_failed"));
        assert_eq!(err.upstream_code, Some(4011));
        assert!(cache.is_none());

        // 旧派生形态触发会话过期时先回退原设备形态重传一次，成功即不再刷令牌。
        let mut rejected = false;
        let mut calls = 0usize;
        let res = run_image_upload_loop(
            &mut record,
            &mut renewed,
            &[],
            &mut cache,
            |secret, shape_fallback_used| {
                let derived = (!shape_fallback_used).then(|| json!({ "derived": true }));
                Ok((secret.clone(), derived))
            },
            |active, _| {
                calls += 1;
                if active["derived"] == json!(true) {
                    Err(errors::expired())
                } else {
                    Ok(HashMap::from([("h1".to_string(), "img_1".to_string())]))
                }
            },
            |_| rejected = true,
            |_| panic!("must not refresh after shape fallback succeeds"),
        )
        .expect("fallback retry succeeds");
        assert!(rejected);
        assert_eq!(calls, 2);
        assert!(!renewed);
        assert_eq!(res.unwrap().get("h1").map(String::as_str), Some("img_1"));
    }
}
