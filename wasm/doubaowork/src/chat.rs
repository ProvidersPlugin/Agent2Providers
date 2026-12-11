use std::collections::BTreeSet;

use agent2api_wasm_sdk::{self as sdk, json, Result, Value};

use crate::{
    account::{self, Snapshot},
    catalog,
    credentials::Credentials,
    endpoints::{self, ReadEndpoint},
    errors, network, prompt, session,
    stream::{Decoder, Delta, Parser},
};

pub(super) struct Output {
    id: String,
    model: String,
    started: bool,
}
impl Output {
    fn start(&mut self) -> Result<()> {
        if !self.started {
            sdk::stream_head(200)?;
            self.started = true;
        }
        Ok(())
    }
    fn delta(&mut self, delta: Value, reason: Value) -> Result<()> {
        self.start()?;
        sdk::stream_event(
            &json!({"id":self.id,"object":"chat.completion.chunk","created":sdk::now()/1000,"model":self.model,"choices":[{"index":0,"delta":delta,"finish_reason":reason}]}),
        )
    }
}

pub fn forward(params: &Value) -> Result<Value> {
    let mut output = Output {
        id: format!("chatcmpl-{}", prompt::uuid()?),
        model: params["body"]["model"].as_str().unwrap_or("").into(),
        started: false,
    };
    let result = run(params, &mut output);
    if let Err(error) = &result {
        if output.started {
            let _ = sdk::stream_event(
                &json!({"error":{"message":error.message,"code":error.code,"status":error.status,"upstream_code":error.upstream_code}}),
            );
        }
    }
    result
}
fn run(params: &Value, output: &mut Output) -> Result<Value> {
    let current = account::current()?;
    current.verify()?;
    let prompt::Prepared {
        text,
        instruction,
        history,
        images,
        bridge,
    } = prompt::prepare(&params["body"])?;
    let Value::Array(history) = history else {
        return Err(errors::protocol("豆包工作对话历史格式无效"));
    };
    let target = catalog::target(params)?;
    let credentials = current
        .credentials
        .with_runtime_device(target.device_id.as_deref());
    credentials.chat_context()?;
    let mut attachments = Vec::new();
    for image in images {
        attachments.push(sdk::host(
            "doubao.image.upload",
            json!({"resource":image.id}),
        )?);
        image.remove()?;
    }
    let state_key = session::key(
        &current.id,
        &target.model.id,
        history.first().unwrap_or(&Value::Null),
    );
    let mut continuation = None;
    if let Some(stored) = session::load(&state_key) {
        if stored.count <= history.len()
            && stored.digest == session::digest(&history[..stored.count])
        {
            let fresh = history[stored.count..]
                .iter()
                .filter(|message| message["role"].as_str() != Some("assistant"))
                .cloned()
                .collect::<Vec<_>>();
            if fresh.len() == 1 && fresh[0]["role"].as_str() == Some("user") {
                continuation = Some((stored, Value::Array(fresh)));
            }
        }
    }
    let resumed_text = continuation.as_ref().map(|(_, fresh)| {
        let content = &fresh[0]["content"];
        let body = if content.is_string() {
            content.as_str().unwrap_or("").to_string()
        } else {
            fresh.to_string()
        };
        format!("{instruction}{body}")
    });
    let continue_meta = continuation
        .as_ref()
        .map(|(stored, _)| prompt::Continue {
            conversation_id: stored.conversation_id.as_str(),
            section_id: stored.section_id.as_str(),
            last_message_index: stored.latest_index,
        });
    let retry_attachments = attachments.clone();
    let body = prompt::payload(
        &target.bot,
        &target.model,
        resumed_text.as_deref().unwrap_or(&text),
        attachments,
        &params["body"],
        false,
        continue_meta.as_ref(),
    )?;
    let mut decoder = Decoder::default();
    let mut result = consume(
        &current,
        &credentials,
        ReadEndpoint::Chat,
        &body,
        &mut decoder,
        Some(&mut *output),
        !bridge.active(),
    );
    if result.is_err() && continue_meta.is_some() && !output.started {
        let body = prompt::payload(
            &target.bot,
            &target.model,
            &text,
            retry_attachments,
            &params["body"],
            false,
            None,
        )?;
        decoder = Decoder::default();
        result = consume(
            &current,
            &credentials,
            ReadEndpoint::Chat,
            &body,
            &mut decoder,
            Some(&mut *output),
            !bridge.active(),
        );
    }
    result?;
    current.unchanged()?;
    if let (Some(conversation_id), Some(user_index)) =
        (decoder.conversation_id.clone(), decoder.user_index)
    {
        let stored = session::Stored {
            conversation_id,
            section_id: decoder.section_id.clone().unwrap_or_default(),
            latest_index: user_index.saturating_add(1),
            count: history.len(),
            digest: session::digest(&history),
        };
        let _ = session::save(&state_key, &stored);
    }
    let mut consumed = BTreeSet::new();
    loop {
        let receipt = sdk::host("doubao.turn.receipt", json!({}))?;
        let task = receipt["tasks"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|task| {
                task["completed"] != true
                    && task["task_id"]
                        .as_str()
                        .is_some_and(|id| !consumed.contains(id))
            })
            .cloned();
        let Some(task) = task else {
            break;
        };
        let id = task["task_id"]
            .as_str()
            .ok_or_else(|| errors::protocol("豆包工作任务标识无效"))?
            .to_string();
        if consumed.len() >= 100 || !consumed.insert(id.clone()) {
            return Err(errors::protocol("豆包工作异步任务数量超过限制"));
        }
        consume(
            &current,
            &credentials,
            ReadEndpoint::AsyncChunk,
            &json!({"task_id":id,"seq_start":0,"append_scene":task["append_scene"],"ext":{}}),
            &mut decoder,
            Some(&mut *output),
            !bridge.active(),
        )?;
    }
    if let Some(error) = decoder.restriction().cloned() {
        sdk::host("doubao.turn.finish", json!({}))?;
        return Err(error);
    }
    if decoder.text.is_empty() && decoder.image_urls().is_empty() {
        return Err(errors::protocol("豆包工作未返回回答或图片"));
    }
    let images = decoder.image_markdown();
    if bridge.active() {
        let mut message = bridge.message(&decoder.text)?;
        if message["tool_calls"].is_null() && !images.is_empty() {
            message["content"] = json!(format!(
                "{}{images}",
                message["content"].as_str().unwrap_or("")
            ));
        }
        if !decoder.reasoning.is_empty() {
            message["reasoning_content"] = json!(decoder.reasoning);
        }
        let reason = if message["tool_calls"].is_array() {
            "tool_calls"
        } else {
            "stop"
        };
        if let Some(calls) = message["tool_calls"].as_array_mut() {
            for (index, call) in calls.iter_mut().enumerate() {
                call["index"] = json!(index);
            }
        }
        output.delta(message, Value::Null)?;
        sdk::host("doubao.turn.finish", json!({}))?;
        output.delta(json!({}), json!(reason))?;
    } else {
        if !images.is_empty() {
            output.delta(json!({"role":"assistant","content":images}), Value::Null)?;
        }
        sdk::host("doubao.turn.finish", json!({}))?;
        output.delta(json!({}), json!("stop"))?;
    }
    sdk::stream_bytes(b"data: [DONE]\n\n")?;
    Ok(Value::Null)
}

pub fn consume(
    current: &Snapshot,
    credentials: &Credentials,
    endpoint: ReadEndpoint,
    body: &Value,
    decoder: &mut Decoder,
    mut output: Option<&mut Output>,
    emit_deltas: bool,
) -> Result<()> {
    credentials.chat_context()?;
    current.unchanged()?;
    let mut response = sdk::http::open(
        "POST",
        &network::url(credentials, endpoint),
        network::headers(credentials, endpoint),
        Some(body),
    )
    .map_err(errors::transport)?;
    if response.status != 200
        || !response
            .header_values("content-type")
            .iter()
            .any(|value| value.to_ascii_lowercase().starts_with("text/event-stream"))
    {
        let status = response.status;
        let bytes = response
            .bytes(endpoints::MAX_RESPONSE)
            .map_err(errors::transport)?;
        let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        return Err(errors::upstream(status, &value, endpoint));
    }
    decoder.begin_stream();
    let mut parser = Parser::default();
    let mut done = false;
    let mut received = 0usize;
    'read: while let Some(bytes) = response.read().map_err(errors::transport)? {
        received += bytes.len();
        if received > 64 * 1024 * 1024 {
            return Err(errors::protocol("豆包工作流式回答超过大小限制"));
        }
        for (event, data) in parser.push(&bytes)? {
            let (deltas, end) = decoder.frame(&event, &data)?;
            done |= end;
            if emit_deltas && decoder.restriction().is_none() {
                if let Some(output) = output.as_deref_mut() {
                    for delta in deltas {
                        output.delta(
                            match delta {
                                Delta::Text(text) => json!({"role":"assistant","content":text}),
                                Delta::Reasoning(text) => json!({"reasoning_content":text}),
                            },
                            Value::Null,
                        )?;
                    }
                }
            }
        }
        if done {
            break 'read;
        }
    }
    parser.finish()?;
    if !done {
        return Err(errors::protocol(
            "豆包工作在本轮结束前断开，未把部分回答当成成功",
        ));
    }
    current.unchanged()
}
