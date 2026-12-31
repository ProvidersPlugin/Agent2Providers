//! 主动标准Chat SSE；协议转换由SDK持有，必须真实DONE，完整保留工具/思考/usage。
//! 流开始后的额度换号和错误元数据传递仍依赖宿主，包内不能回滚已下发文本。
use super::{catalog, errors, headers, network, normalize, reasoning, session, unflag};
use agent2api_wasm_sdk::{
    self as sdk, chat_content_filter::ChatContentFilter, json, protocol::Converter,
    sse::SseDecoder, Error, Result, Value,
};

fn extract_declared_tools(body: &Value) -> Vec<String> {
    if body["tool_choice"]
        .as_str()
        .is_some_and(|choice| choice.eq_ignore_ascii_case("none"))
    {
        return Vec::new();
    }
    body["tools"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|tool| {
            tool["function"]["name"]
                .as_str()
                .or_else(|| tool["name"].as_str())
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .map(str::to_string)
        })
        .collect()
}

fn is_custom_model(model: &str) -> bool {
    model.starts_with("custom:") || model.starts_with("custom-local:")
}

fn is_error_response(response: &agent2api_wasm_sdk::http::Response) -> bool {
    !(200..300).contains(&response.status)
        || response
            .header_values("content-type")
            .iter()
            .any(|s| s.to_ascii_lowercase().contains("application/json"))
}

pub fn forward(mut params: Value) -> Result<()> {
    let current = session::ensure(false)?;
    let model = params["body"]["model"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("auto")
        .to_string();
    let declared = catalog::check(&current, &model)?;
    if declared.as_ref().is_some_and(|row| row["kind"] == "image") {
        return Err(Error::http(400, "请通过图片接口使用该模型"));
    }
    if !params["body"].is_object() {
        return Err(Error::http(400, "WorkBuddy请求体必须为对象"));
    }
    // 轮次摘要必须取归一化之前的原始入站消息：归一化会改写角色与图片形态，
    // 也会补系统提示；拿它算摘要会改变同一会话的轮次标识。
    let mut chat_headers = headers::conversation(&current.secret, &params, &params["body"])?;
    if is_custom_model(&model) {
        if let Some(obj) = chat_headers.as_object_mut() {
            obj.remove("X-Private-Data");
            obj.remove("X-Agent-Intent");
        }
    }
    // 正文从入站参数里移交出去：整条出站链路只保留这一份，不再复制。
    let mut body = match params.as_object_mut().and_then(|object| object.remove("body")) {
        Some(body) => body,
        None => return Err(Error::http(400, "WorkBuddy请求体必须为对象")),
    };
    let declared_tools = extract_declared_tools(&body);
    let report = normalize::normalize_outbound(&mut body, &current.secret);
    unflag::unflag_messages(&mut body);
    body["model"] = json!(model);
    body["stream"] = json!(true);
    let _ = (report.notable(), report.describe());
    reasoning::normalize_outbound(&mut body, declared.as_ref());
    let messages = body["messages"]
        .as_array_mut()
        .filter(|messages| !messages.is_empty())
        .ok_or_else(|| Error::http(400, "WorkBuddy请求必须包含非空messages数组"))?;
    if messages.iter().any(|message| !message.is_object()) {
        return Err(Error::http(400, "WorkBuddy消息必须为对象"));
    }
    if !messages[0]["role"]
        .as_str()
        .is_some_and(|role| role.eq_ignore_ascii_case("system"))
    {
        messages.insert(
            0,
            json!({ "role": "system", "content": unflag::DEFAULT_SYSTEM }),
        );
    }

    let sys_key = unflag::system_key(&body);
    let cached_mode = sys_key
        .as_deref()
        .map(unflag::load_mode)
        .unwrap_or(unflag::PromptMode::Default);
    let tried_comma = matches!(
        cached_mode,
        unflag::PromptMode::Comma | unflag::PromptMode::Moved
    );
    let tried_moved = matches!(cached_mode, unflag::PromptMode::Moved);
    match cached_mode {
        unflag::PromptMode::Comma => {
            let _ = unflag::comma_pause(&mut body);
        }
        unflag::PromptMode::Moved => {
            let _ = unflag::system_as_user(&mut body);
        }
        unflag::PromptMode::Default => {}
    }

    let endpoint = current.endpoint()?;
    let response = network::open_chat(
        &endpoint,
        "/v2/chat/completions",
        chat_headers.clone(),
        &body,
    )?;
    if is_error_response(&response) {
        let mut reply = network::read(response, 1024 * 1024)?;
        if unflag::is_unapproved_channel(reply.status, &reply.value) {
            let mut replay_blocked = false;
            if !tried_comma {
                let (changed, touched_system) = unflag::comma_pause(&mut body);
                if changed {
                    match network::open_chat(
                        &endpoint,
                        "/v2/chat/completions",
                        chat_headers.clone(),
                        &body,
                    ) {
                        Ok(retry_resp) => {
                            if !is_error_response(&retry_resp) {
                                if touched_system {
                                    if let Some(key) = sys_key.as_deref() {
                                        unflag::save_mode(key, unflag::PromptMode::Comma);
                                    }
                                }
                                return stream_response(retry_resp, &current, &model, &declared_tools);
                            }
                            reply = network::read(retry_resp, 1024 * 1024)?;
                        }
                        Err(err) if unflag::is_replay_blocked(&err) => {
                            if let Some(key) = sys_key.as_deref() {
                                unflag::save_mode(
                                    key,
                                    unflag::fallback_mode_after_comma(touched_system),
                                );
                            }
                            replay_blocked = true;
                        }
                        Err(err) => return Err(err),
                    }
                }
            }
            if !replay_blocked
                && !tried_moved
                && unflag::is_unapproved_channel(reply.status, &reply.value)
                && unflag::system_as_user(&mut body)
            {
                match network::open_chat(&endpoint, "/v2/chat/completions", chat_headers, &body) {
                    Ok(retry_resp) => {
                        if !is_error_response(&retry_resp) {
                            if let Some(key) = sys_key.as_deref() {
                                unflag::save_mode(key, unflag::PromptMode::Moved);
                            }
                            return stream_response(retry_resp, &current, &model, &declared_tools);
                        }
                        reply = network::read(retry_resp, 1024 * 1024)?;
                    }
                    Err(err) if unflag::is_replay_blocked(&err) => {
                        if let Some(key) = sys_key.as_deref() {
                            unflag::save_mode(key, unflag::PromptMode::Moved);
                        }
                    }
                    Err(err) => return Err(err),
                }
            }
        }
        return Err(errors::upstream(
            reply.status,
            &reply.value,
            &current.secrets(),
        ));
    }
    stream_response(response, &current, &model, &declared_tools)
}

fn stream_response(
    mut response: agent2api_wasm_sdk::http::Response,
    current: &session::Session,
    model: &str,
    declared_tools: &[String],
) -> Result<()> {
    let mut converter = Converter::new("chat", &model)?;
    let mut decoder = SseDecoder::default();
    let mut filter = ChatContentFilter::with_label(declared_tools.to_vec(), "WorkBuddy 国际版");
    let mut started = false;
    let mut done = false;
    let result = (|| {
        while let Some(bytes) = response.read()? {
            let output = converter.push(&bytes)?;
            for event in decoder.push(&output)? {
                emit(
                    &event,
                    &current.secrets(),
                    &mut filter,
                    &mut started,
                    &mut done,
                )?;
            }
            if done {
                break;
            }
        }
        let tail = converter.finish()?;
        let mut events = decoder.push(&tail)?;
        events.extend(decoder.push(b"\n\n")?);
        for event in events {
            emit(
                &event,
                &current.secrets(),
                &mut filter,
                &mut started,
                &mut done,
            )?;
        }
        if !done || !started {
            return Err(Error::http(502, "WorkBuddy响应未完整结束"));
        }
        sdk::stream_bytes(b"data: [DONE]\n\n")?;
        Ok(())
    })();
    if let Err(mut error) = result {
        error.message = errors::clean(&error.message, &current.secrets());
        if started {
            sdk::stream_event(
                &json!({ "error": { "message": error.message, "status": error.status.unwrap_or(502),
            "code": error.upstream_code, "providerCode": error.code, "resetAt": error.reset_at,
            "credentialScope": error.credential_scope, "type": "upstream_error" } }),
            )?;
        }
        return Err(error);
    }
    Ok(())
}
fn emit(
    event: &str,
    secrets: &[&str],
    filter: &mut ChatContentFilter,
    started: &mut bool,
    done: &mut bool,
) -> Result<()> {
    if *done {
        return Err(Error::http(502, "WorkBuddy结束后出现额外事件"));
    }
    if event.trim() == "[DONE]" {
        let tail = filter.finish()?;
        for chunk in tail.chunks {
            if !*started {
                sdk::stream_head(200)?;
                *started = true;
            }
            sdk::stream_event(&chunk)?;
        }
        *done = true;
        return Ok(());
    }
    let value: Value =
        serde_json::from_str(event).map_err(|_| Error::http(502, "WorkBuddy流式JSON无效"))?;
    validate_chunk(&value, secrets)?;
    let filtered = filter.push_chunk(value)?;
    if filtered.send_keepalive && *started {
        sdk::stream_bytes(b": keepalive\n\n")?;
    }
    for chunk in filtered.chunks {
        if !*started {
            sdk::stream_head(200)?;
            *started = true;
        }
        // 是否剥除纯换行由宿主开关消费sse_strip_newline_chunks，不能在包内无条件吞帧。
        sdk::stream_event(&chunk)?;
    }
    Ok(())
}

fn validate_chunk(value: &Value, secrets: &[&str]) -> Result<()> {
    if errors::failed(200, value) {
        return Err(errors::upstream(200, value, secrets));
    }
    // 有些失败帧只有 finish_reason，不能据此推断限额或凭据状态。
    if value["choices"].as_array().is_some_and(|choices| {
        choices.iter().any(|choice| choice["finish_reason"] == "error")
    }) {
        return Err(Error::http(502, "WorkBuddy流异常结束"));
    }
    if !value["choices"].is_array() && !value["usage"].is_object() {
        return Err(Error::http(502, "WorkBuddy流缺少choices或usage"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_finish_without_an_upstream_code_is_a_stream_failure() {
        let frame = json!({"choices": [{"finish_reason": "stop"}, {"finish_reason": "error"}]});
        let err = validate_chunk(&frame, &[]).unwrap_err();
        assert_eq!(err.status, Some(502));
        assert_eq!(err.upstream_code, None);
    }

    #[test]
    fn accepts_normal_chunks_and_usage() {
        for reason in [None, Some("stop"), Some("length"), Some("tool_calls")] {
            let frame = json!({"choices": [{"finish_reason": reason}]});
            validate_chunk(&frame, &[]).unwrap();
        }
        validate_chunk(&json!({"usage": {"total_tokens": 9}}), &[]).unwrap();
    }
}
