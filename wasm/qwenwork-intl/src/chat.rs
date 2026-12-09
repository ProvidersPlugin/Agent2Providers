//! 千问办公国际 COSY 对话按原生基线迁移，国际兼容性未实测；只走固定 gateway，不在本机执行工具。
//! 首帧前有限排队/同账号续期；出流后错误正式返回，不换设备、账号或伪造成功。
use super::{
    account, client, cosy, endpoints, errors, maas, models,
    output::{self, Event, Output},
    protocol, refresh,
};
use agent2api_wasm_sdk::{self as sdk, http, json, sse::SseDecoder, Error, Result, Value};

/// 编码后请求的受控传输容量，直接取插件通道的单条消息上限；原始请求体按 base64 膨胀留出三分余量。
const MAX_ENCODED: usize = agent2api_wasm_sdk::MAX_MESSAGE;
struct Failure {
    error: Error,
    started: bool,
}
pub fn forward(params: &Value) -> Result<()> {
    let body = &params["body"];
    if !body.is_object() {
        return Err(Error::http(400, "千问办公请求体必须是 JSON 对象"));
    }
    if http::json_exceeds(body, MAX_ENCODED / 4 * 3)? {
        return Err(Error::http(
            413,
            "千问办公输入超过当前受控传输容量，请缩小内容；未截断消息",
        )
        .with_code("plugin_request_too_large"));
    }
    let model_name = body["model"].as_str().unwrap_or("");
    let mut snapshot = refresh::ensure(false)?;
    let mut model = models::resolve(model_name, &snapshot)?;
    if model["config"]["channel"] == "maas" {
        return maas::forward(body, model_name, &model, &mut snapshot);
    }
    let mut renewed = false;
    loop {
        account::unchanged(&snapshot)?;
        let payload = protocol::build(body, &model, &snapshot.credentials)?;
        let thinking = payload.thinking;
        let raw = serde_json::to_vec(&payload.value)
            .map_err(|_| Error::http(400, "千问办公请求体无法编码"))?;
        drop(payload);
        if raw.len() > MAX_ENCODED / 4 * 3 {
            return Err(Error::http(
                413,
                "千问办公编码请求超过当前受控传输容量，请缩小内容；未截断消息",
            )
            .with_code("plugin_request_too_large"));
        }
        let encoded = cosy::encode(&raw);
        drop(raw);
        let mut headers = cosy::headers(Some(&encoded), endpoints::CHAT, &snapshot.credentials)?;
        headers["Content-Type"] = json!("application/json");
        headers["Accept"] = json!("text/event-stream");
        headers["Cache-Control"] = json!("no-cache");
        headers["Accept-Encoding"] = json!("identity");
        headers["X-Model-Key"] = model["upstreamKey"].clone();
        headers["X-Model-Source"] = model["config"]["source"].clone();
        account::unchanged(&snapshot)?;
        let response = http::open_raw(
            "POST",
            &client::url(endpoints::CHAT)?,
            headers,
            Some(&encoded),
        )
        .map_err(|error| client::transport(error, "对话"))?;
        drop(encoded);
        match consume(response, model_name, thinking, &snapshot) {
            Ok(()) => return Ok(()),
            Err(Failure {
                error,
                started: true,
                ..
            }) => return Err(error),
            Err(Failure {
                error,
                started: false,
                ..
            }) => {
                if error.code.as_deref() == Some("qwenwork_auth_expired")
                    && !renewed
                    && snapshot.credentials.can_refresh()
                {
                    renewed = true;
                    account::unchanged(&snapshot)?;
                    let original = snapshot.credentials.binding();
                    snapshot = refresh::ensure(true)?;
                    if snapshot.credentials.binding() != original {
                        return Err(account::changed());
                    }
                    model = models::resolve(model_name, &snapshot)?;
                    continue;
                }
                return Err(error);
            }
        }
    }
}
fn consume(
    mut response: http::Response,
    model: &str,
    thinking: bool,
    snapshot: &account::Snapshot,
) -> std::result::Result<(), Failure> {
    let mut output = Output::new(model, thinking).map_err(|error| Failure {
        error,
        started: false,
    })?;
    let status = response.status;
    let content_type = response.headers["content-type"]
        .as_str()
        .unwrap_or("")
        .to_ascii_lowercase();
    if !(200..300).contains(&status)
        || content_type.contains("json")
        || content_type.contains("html")
    {
        let bytes = response.bytes(1024 * 1024).map_err(|error| Failure {
            error: client::transport(error, "对话"),
            started: false,
        })?;
        let value = serde_json::from_slice(&bytes).unwrap_or_else(|_| {
            json!(String::from_utf8_lossy(&bytes)
                .chars()
                .take(16 * 1024)
                .collect::<String>())
        });
        return Err(Failure {
            error: errors::failure(status, &value),
            started: false,
        });
    }
    let mut decoder = SseDecoder::default();
    let result = (|| -> Result<()> {
        while let Some(bytes) = response
            .read()
            .map_err(|error| client::transport(error, "对话"))?
        {
            for data in decoder.push(&bytes)? {
                match output::parse(&data)? {
                    Event::Skip => {}
                    Event::Done => {
                        account::unchanged(snapshot)?;
                        return output.finish();
                    }
                    Event::Chunk(chunk) => {
                        account::unchanged(snapshot)?;
                        output.consume(chunk)?;
                    }
                }
            }
        }
        // 部分COSY流以finish_reason和统计帧结束，不再发[DONE]；补全尾帧后仍严格核对真实结束原因。
        for data in decoder.push(b"\n\n")? {
            match output::parse(&data)? {
                Event::Skip => {}
                Event::Done => {
                    account::unchanged(snapshot)?;
                    return output.finish();
                }
                Event::Chunk(chunk) => {
                    account::unchanged(snapshot)?;
                    output.consume(chunk)?;
                }
            }
        }
        account::unchanged(snapshot)?;
        output.finish()
    })();
    if let Err(error) = result {
        if output.started {
            if let Err(send) = sdk::stream_event(&errors::event(&error)) {
                return Err(Failure {
                    error: send,
                    started: true,
                });
            }
        }
        return Err(Failure {
            error,
            started: output.started,
        });
    }
    Ok(())
}
