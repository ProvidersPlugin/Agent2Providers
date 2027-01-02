//! Trae CN 对话转发主入口与三级通道编排：
//! 1. 首选官方加密 Agent v5 通道（支持本轮内联图片上传与工具桥接）；
//! 2. 仅当请求无法由 v5 承载（如外链图片）或上游返回 v5 端点不存在（HTTP 404）时才回退旧通道；
//!    其余 v5 首帧前失败直接返回真实报错，避免误撞已封严老通道/v3 掩盖根因；
//! 3. 首帧发出后绝不重放；旧形态或缺失设备标识的账号自动在出站请求头派生稳定 15 位 + 64 位设备形态。

use std::collections::HashMap;

use agent2api_wasm_sdk::{self as sdk, http, Error, Result, Value};
use sha2::Digest;

use super::{
    account,
    chat_channels::{
        clear_v3_preferred, fetch_session_usage_on, is_request_level_error, is_v3_preferred,
        load_shape_mode, prepare_uploaded_images, resolve_v5_attempt, save_shape_mode,
        try_agent_v3, try_agent_v5, ChannelAttempt, DeviceShapeMode, V5Next,
    },
    client, credentials, device, endpoints, errors,
    events::Decoder,
    headers, models, payload, refresh,
    stream::Output,
    util,
};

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

fn consume(
    mut response: http::Response,
    output: &mut Output,
    secret: &Value,
    use_ide_client: bool,
) -> Result<()> {
    let mut decoder = Decoder::default();
    let mut backfill = |sid: &str, input: i64, output_tokens: i64| {
        fetch_session_usage_on(
            endpoints::AGENT,
            secret,
            use_ide_client,
            sid,
            input,
            output_tokens,
        )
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
    if prepared.has_images() && routes.iter().all(|r| r.supports_images == Some(false)) {
        return Err(Error::http(
            400,
            "Trae 当前账号目录明确此模型不支持图片，请选择支持图片的模型",
        )
        .with_code("trae_route_capability"));
    }

    let mut image_upload_cache: Option<Option<HashMap<String, String>>> = None;
    let uploaded_images =
        prepare_uploaded_images(&prepared, &mut record, &mut renewed, &mut image_upload_cache)?;

    // 1. 首选官方加密 v5 通道（支持纯文本、工具调用、已上传内联图片与跨轮会话延续）；
    //    - 首帧前 403 trae_access_rejected 仅允许受控回退一次 agent_v3（严禁落入 legacy）；
    //    - 仅在请求无法承载（如外链图片）或上游明确返回端点不存在（HTTP 404）时才回退旧通道。
    let mut v5_pre_error: Option<(Error, bool)> = None;
    if let Some(ref img_map) = uploaded_images {
        let attempt = try_agent_v5(
            &mut record,
            &mut renewed,
            &model,
            &shown,
            &session,
            &routes,
            &prepared,
            img_map,
        )?;
        match resolve_v5_attempt(attempt) {
            V5Next::Return(result) => return result,
            V5Next::FallbackV3Only(v5_error) => {
                let v3_route = routes
                    .iter()
                    .find(|r| !prepared.has_images() || r.supports_images != Some(false))
                    .unwrap_or(&routes[0])
                    .clone();
                return match try_agent_v3(
                    &mut record,
                    &mut renewed,
                    &model,
                    &shown,
                    &session,
                    &v3_route,
                    &prepared,
                    img_map,
                    false,
                )? {
                    ChannelAttempt::Handled(result) => result,
                    ChannelAttempt::Skipped | ChannelAttempt::EndpointNotFound(_) => Err(v5_error),
                    ChannelAttempt::PreStreamError { error, .. } => {
                        if matches!(
                            error.code.as_deref(),
                            Some("aborted" | "trae_session_expired")
                        ) || is_request_level_error(&error)
                        {
                            Err(error)
                        } else {
                            Err(v5_error)
                        }
                    }
                };
            }
            V5Next::Fallback(err) => {
                v5_pre_error = err.map(|error| (error, false));
            }
        }
    }

    // 2. 若已记住 v3 优先，尝试加密 Agent v3。
    let v3_route = routes[0].clone();
    let mut tried_v3 = false;
    let mut v3_pre_error: Option<(Error, bool)> = None;
    if let Some(ref img_map) = uploaded_images {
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
                img_map,
                false,
            )? {
                ChannelAttempt::Handled(result) => return result,
                ChannelAttempt::Skipped => {}
                ChannelAttempt::EndpointNotFound(error) => {
                    if let Ok(latest) = credentials::parse(&record["secret"]) {
                        clear_v3_preferred(&latest);
                    }
                    v3_pre_error = Some((error, false));
                }
                ChannelAttempt::PreStreamError {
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

    // 3. 兜底路径：旧通道 `llm_utils_chat`（同时承载外链图片透传）。
    let declared_tools = prepared.declared_tool_names();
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
            let derived =
                if device::is_old_shape(&secret) && shape_mode != DeviceShapeMode::Rejected {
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
            let mut output = Output::with_tools(&shown, declared_tools.clone())?;
            let result = if !(200..300).contains(&status) || json_response {
                match client::read(response) {
                    Ok(reply) => Err(errors::upstream_on("legacy", status, &reply.body)),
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
                    stored_4011 = Some(error);
                    try_shaped = true;
                }
                Err(error)
                    if using_shaped && error.code.as_deref() == Some("trae_session_expired") =>
                {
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

    if last.upstream_code == Some(4011) && !tried_v3 {
        if let Some(ref img_map) = uploaded_images {
            match try_agent_v3(
                &mut record,
                &mut renewed,
                &model,
                &shown,
                &session,
                &v3_route,
                &prepared,
                img_map,
                true,
            )? {
                ChannelAttempt::Handled(result) => return result,
                ChannelAttempt::Skipped | ChannelAttempt::EndpointNotFound(_) => {}
                ChannelAttempt::PreStreamError {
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
    }

    if last.upstream_code == Some(4011) {
        if let Some((v3_error, true)) = v3_pre_error {
            return Err(v3_error);
        }
        if let Some((v5_error, _)) = v5_pre_error {
            if v5_error.status == Some(403) && v5_error.upstream_code == Some(4011) {
                return Err(v5_error);
            }
        }
    }

    Err(last)
}
