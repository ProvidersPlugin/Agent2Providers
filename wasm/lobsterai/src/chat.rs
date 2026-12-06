//! 上游仅收 SSE；保留原消息及工具历史，按当前模型目录映射官方思考方言。
//! 空帧不提交成功响应，先排除流内业务失败；已输出后绝不从头重试。

use super::{account, errors, models, reasoning, upstream, version};
use agent2api_wasm_sdk::{self as sdk, http, json, Error, Result, Value};
use base64::{engine::general_purpose::STANDARD, Engine};

trait StreamSink {
    fn validate(&self, account: &Value) -> Result<()>;
    fn head(&mut self, status: u16) -> Result<()>;
    fn bytes(&mut self, bytes: &[u8]) -> Result<()>;
}

struct HostSink;

impl StreamSink for HostSink {
    fn validate(&self, account: &Value) -> Result<()> {
        account::validate_current(account)
    }

    fn head(&mut self, status: u16) -> Result<()> {
        sdk::stream_head(status)
    }

    fn bytes(&mut self, bytes: &[u8]) -> Result<()> {
        sdk::stream_bytes(bytes)
    }
}

struct Output<S = HostSink> {
    pending: Vec<Vec<u8>>,
    pending_bytes: usize,
    started: bool,
    completed: bool,
    meaningful: bool,
    finished: bool,
    account: Value,
    sink: S,
}

impl Output<HostSink> {
    fn new(account: Value) -> Self {
        Self::with_sink(account, HostSink)
    }
}

impl<S: StreamSink> Output<S> {
    fn with_sink(account: Value, sink: S) -> Self {
        Self {
            pending: Vec::new(),
            pending_bytes: 0,
            started: false,
            completed: false,
            meaningful: false,
            finished: false,
            account,
            sink,
        }
    }

    fn start(&mut self) -> Result<()> {
        self.sink.validate(&self.account)?;
        if !self.started {
            self.sink.head(200)?;
            self.started = true;
        }
        for bytes in self.pending.drain(..) {
            self.sink.bytes(&bytes)?;
        }
        self.pending_bytes = 0;
        Ok(())
    }

    fn event(&mut self, data: &str) -> Result<()> {
        self.sink.validate(&self.account)?;
        if self.completed {
            return Ok(());
        }
        if data.trim() == "[DONE]" {
            if !self.meaningful && !self.finished {
                return Err(Error::http(502, "LobsterAI 未返回有效回答或结束原因"));
            }
            self.start()?;
            self.sink.bytes(b"data: [DONE]\n\n")?;
            self.completed = true;
            return Ok(());
        }
        let value: Value = serde_json::from_str(data)
            .map_err(|_| Error::http(502, "LobsterAI 流式事件不是有效 JSON"))?;
        if let Some(error) = errors::event(&value) {
            return Err(error);
        }
        let choices = value["choices"]
            .as_array()
            .ok_or_else(|| Error::http(502, "LobsterAI 流式事件缺少 choices"))?;
        for choice in choices {
            let delta = &choice["delta"];
            if !delta.is_null() && !delta.is_object() {
                return Err(Error::http(502, "LobsterAI 流式增量格式无效"));
            }
            self.meaningful |= delta["content"]
                .as_str()
                .is_some_and(|text| !text.is_empty())
                || delta["content"]
                    .as_array()
                    .is_some_and(|items| !items.is_empty())
                || delta["tool_calls"]
                    .as_array()
                    .is_some_and(|items| !items.is_empty())
                || delta["function_call"].is_object()
                || delta["reasoning_content"]
                    .as_str()
                    .is_some_and(|text| !text.is_empty())
                || delta["reasoning"]
                    .as_str()
                    .is_some_and(|text| !text.is_empty());
            if let Some(reason) = choice["finish_reason"]
                .as_str()
                .map(str::trim)
                .filter(|reason| !reason.is_empty())
            {
                if reason.eq_ignore_ascii_case("content_filter")
                    || reason.eq_ignore_ascii_case("safety")
                {
                    return Err(errors::upstream(403, &json!({ "code": "content_filter" })));
                }
                self.finished = true;
            }
        }
        let mut chunk = value;
        if let Some(usage) = chunk.get_mut("usage").and_then(Value::as_object_mut) {
            if !usage.contains_key("completion_tokens_details") {
                if let Some(reasoning) = usage
                    .get("reasoning_tokens")
                    .cloned()
                    .filter(|value| value.is_u64())
                {
                    usage.insert(
                        "completion_tokens_details".into(),
                        json!({ "reasoning_tokens": reasoning }),
                    );
                }
            }
        }
        let bytes = format!("data: {chunk}\n\n").into_bytes();
        if self.started {
            return self.sink.bytes(&bytes);
        }
        self.pending_bytes = self.pending_bytes.saturating_add(bytes.len());
        if self.pending_bytes > 1024 * 1024 {
            return Err(Error::http(502, "LobsterAI 连续返回空事件，未收到有效回答"));
        }
        self.pending.push(bytes);
        if self.meaningful || self.finished {
            self.start()?;
        }
        Ok(())
    }

    fn finish_sse(&mut self, decoder: Decoder) -> Result<()> {
        for (event, data) in decoder.finish()? {
            if event == "error" {
                return Err(errors::stream_error(&data));
            }
            self.event(&data)?;
        }
        if self.completed {
            return Ok(());
        }
        if self.finished {
            // 上游已返回有效 finish_reason 并正常关闭连接但省略了 [DONE]：补发结束标记，避免宿主误判流未收尾。
            return self.event("[DONE]");
        }
        Err(Error::http(
            502,
            "LobsterAI 上游流提前中断，未收到完整结束标记",
        ))
    }

    fn consume_sse<F>(&mut self, mut read: F) -> Result<()>
    where
        F: FnMut() -> Result<Option<Vec<u8>>>,
    {
        let mut decoder = Decoder::default();
        while let Some(bytes) = read()? {
            for (event, data) in decoder.push(&bytes)? {
                if event == "error" {
                    return Err(errors::stream_error(&data));
                }
                self.event(&data)?;
                if self.completed {
                    return Ok(());
                }
            }
        }
        self.finish_sse(decoder)
    }

    fn consume(&mut self, mut response: http::Response) -> Result<()> {
        let content_type = response
            .headers
            .as_object()
            .and_then(|headers| {
                headers
                    .iter()
                    .find(|(key, _)| key.eq_ignore_ascii_case("content-type"))
            })
            .and_then(|(_, value)| value.as_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        if content_type.contains("application/json") {
            let value = upstream::read_json(response)?;
            if let Some(error) = errors::event(&value) {
                return Err(error);
            }
            let choices = value["choices"]
                .as_array()
                .ok_or_else(|| Error::http(502, "LobsterAI 返回了非对话的 JSON"))?;
            if choices.is_empty() {
                return Err(Error::http(502, "LobsterAI 返回了空回答"));
            }
            let mut chunk = value.clone();
            chunk["object"] = json!("chat.completion.chunk");
            chunk["choices"] = Value::Array(
                choices
                    .iter()
                    .map(|choice| {
                        let mut result = choice.clone();
                        result["delta"] = choice["message"].clone();
                        if let Some(object) = result.as_object_mut() {
                            object.remove("message");
                        }
                        result
                    })
                    .collect(),
            );
            self.event(&chunk.to_string())?;
            return self.event("[DONE]");
        }
        if content_type.contains("text/html") {
            return Err(Error::http(502, "LobsterAI 返回了网页而不是模型回答"));
        }
        self.consume_sse(|| response.read().map_err(upstream::transport))
    }
}

// SDK 解码器仅保留 data；本家 event:error 必须保留事件名，否则纯文字错误失去分类。
#[derive(Default)]
struct Decoder {
    line: Vec<u8>,
    data: Vec<String>,
    event: String,
    bytes: usize,
    skip_lf: bool,
}

impl Decoder {
    fn push(&mut self, input: &[u8]) -> Result<Vec<(String, String)>> {
        let mut events = Vec::new();
        for byte in input {
            if self.skip_lf {
                self.skip_lf = false;
                if *byte == b'\n' {
                    continue;
                }
            }
            if matches!(*byte, b'\r' | b'\n') {
                self.line(&mut events)?;
                self.skip_lf = *byte == b'\r';
            } else {
                if self.line.len().saturating_add(self.bytes) >= 1024 * 1024 {
                    return Err(Error::http(502, "LobsterAI 单个流式事件超过 1 MiB"));
                }
                self.line.push(*byte);
            }
        }
        Ok(events)
    }

    fn line(&mut self, events: &mut Vec<(String, String)>) -> Result<()> {
        if self.line.is_empty() {
            if !self.data.is_empty() || self.event == "error" {
                events.push((std::mem::take(&mut self.event), self.data.join("\n")));
            }
            self.event.clear();
            self.data.clear();
            self.bytes = 0;
        } else {
            let line = std::str::from_utf8(&self.line)
                .map_err(|_| Error::http(502, "LobsterAI 流式事件不是有效 UTF-8"))?;
            if let Some(data) = line.strip_prefix("data:") {
                let data = data.strip_prefix(' ').unwrap_or(data);
                self.bytes = self.bytes.saturating_add(data.len() + 1);
                self.data.push(data.to_string());
            } else if let Some(event) = line.strip_prefix("event:") {
                let event = event.trim();
                if event.len() > 128 {
                    return Err(Error::http(502, "LobsterAI 事件名称超过限制"));
                }
                self.event = event.to_string();
            }
        }
        self.line.clear();
        Ok(())
    }

    fn finish(mut self) -> Result<Vec<(String, String)>> {
        let mut events = Vec::new();
        if !self.line.is_empty() {
            self.line(&mut events)?;
        }
        self.line(&mut events)?;
        Ok(events)
    }
}

fn body(mut params: Value) -> Result<Value> {
    let mut body = sdk::take_body(&mut params).unwrap_or(Value::Null);
    let object = body
        .as_object_mut()
        .ok_or_else(|| Error::http(400, "请求体必须是 JSON 对象"))?;
    let requested = object
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|model| !model.is_empty())
        .ok_or_else(|| Error::http(400, "请求缺少模型名称"))?;
    let model = models::wire_id(requested)?;
    let description = models::for_request(&model)?;
    if object
        .get("messages")
        .and_then(Value::as_array)
        .is_none_or(Vec::is_empty)
    {
        return Err(Error::http(400, "LobsterAI 对话至少需要一条消息"));
    }
    if let Some(messages) = object.get_mut("messages").and_then(Value::as_array_mut) {
        for message in messages {
            if message["role"] == "developer" {
                message["role"] = json!("system");
            }
        }
    }
    if object.get("tool_choice").is_some_and(|value| {
        value.is_null()
            || value.as_str().is_some_and(|text| {
                text.trim().is_empty() || text.trim().eq_ignore_ascii_case("none")
            })
    }) {
        object.remove("tool_choice");
    }
    object.remove("prompt_cache_key");
    object.insert("model".into(), json!(model));
    object.insert("stream".into(), json!(true));
    if object.get("stream_options").is_none_or(Value::is_null) {
        object.insert("stream_options".into(), json!({ "include_usage": true }));
    } else if let Some(options) = object
        .get_mut("stream_options")
        .and_then(Value::as_object_mut)
    {
        options.insert("include_usage".into(), json!(true));
    }
    reasoning::apply(&mut body, &params, &description)?;
    drop(params);
    Ok(body)
}

fn incoming_header(headers: &Value, name: &str) -> Option<String> {
    let value = headers
        .as_object()?
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))?
        .1
        .as_str()?
        .trim();
    (!value.is_empty()
        && value.len() <= 256
        && value.is_ascii()
        && !value.bytes().any(|byte| byte.is_ascii_control()))
    .then(|| value.to_string())
}

fn parse_traceparent(raw: &str) -> Option<(String, String)> {
    let normalized = raw.trim().to_ascii_lowercase();
    let parts: Vec<&str> = normalized.split('-').collect();
    let valid_hex = |part: &str, len: usize| {
        part.len() == len
            && part.bytes().all(|byte| byte.is_ascii_hexdigit())
            && part.bytes().any(|byte| byte != b'0')
    };
    if parts.len() == 4
        && parts[0] == "00"
        && valid_hex(parts[1], 32)
        && valid_hex(parts[2], 16)
        && parts[3].len() == 2
        && parts[3].bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        let trace_id = parts[1].to_string();
        let span_id = parts[2];
        Some((trace_id.clone(), format!("00-{trace_id}-{span_id}-01")))
    } else {
        None
    }
}

fn trace_context(client_headers: &Value) -> Result<(String, String)> {
    if let Some((trace_id, traceparent)) =
        incoming_header(client_headers, "traceparent").and_then(|raw| parse_traceparent(&raw))
    {
        return Ok((trace_id, traceparent));
    }
    let raw = sdk::host("random.bytes", json!({ "length": 24 }))?;
    let mut bytes = STANDARD
        .decode(raw.as_str().unwrap_or(""))
        .map_err(|_| Error::new("安全随机数回应无效"))?;
    if bytes.len() != 24 {
        return Err(Error::new("安全随机数长度无效"));
    }
    if bytes[..16].iter().all(|byte| *byte == 0) {
        bytes[0] = 1;
    }
    if bytes[16..].iter().all(|byte| *byte == 0) {
        bytes[16] = 1;
    }
    let trace_id: String = bytes[..16].iter().map(|byte| format!("{byte:02x}")).collect();
    let span_id: String = bytes[16..].iter().map(|byte| format!("{byte:02x}")).collect();
    let traceparent = format!("00-{trace_id}-{span_id}-01");
    Ok((trace_id, traceparent))
}

fn content_text(content: Option<&Value>) -> Option<String> {
    match content? {
        Value::String(text) => Some(text.clone()),
        Value::Array(parts) => {
            let mut joined = String::new();
            for part in parts {
                let piece = match part {
                    Value::String(text) => Some(text.as_str()),
                    Value::Object(entry) => entry.get("text").and_then(Value::as_str),
                    _ => None,
                };
                if let Some(piece) = piece {
                    joined.push_str(piece);
                }
            }
            (!joined.is_empty()).then_some(joined)
        }
        _ => None,
    }
}

fn user_messages(payload: &Value) -> Vec<String> {
    payload["messages"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|message| {
            message["role"]
                .as_str()
                .is_some_and(|role| role.eq_ignore_ascii_case("user"))
        })
        .filter_map(|message| content_text(message.get("content")))
        .filter(|text| !text.trim().is_empty())
        .collect()
}

pub fn forward(params: Value) -> Result<()> {
    let account = account::prepared()?;
    let client_headers = params.get("headers").cloned().unwrap_or(Value::Null);
    let payload = body(params)?;
    let (trace_id, traceparent) = trace_context(&client_headers)?;
    let client_version = version::resolve();
    account::validate_current(&account)?;
    let token = account::access(&account["secret"])?;
    let mut headers = upstream::headers(Some(&token), Some(&client_version), true);
    headers["content-type"] = json!(incoming_header(&client_headers, "content-type")
        .unwrap_or_else(|| "application/json".to_string()));
    headers["accept"] = json!(incoming_header(&client_headers, "accept")
        .unwrap_or_else(|| "text/event-stream, application/json".to_string()));
    let messages = user_messages(&payload);
    let account_key = account["id"]
        .as_str()
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .or_else(|| account["identity"].as_str().map(str::trim))
        .unwrap_or("");
    let first_user = messages.first().map(String::as_str).unwrap_or("").trim();
    let session_id: String = account::fingerprint(&format!("{account_key}\x1f{first_user}"))
        .chars()
        .take(32)
        .collect();
    headers["traceparent"] = json!(traceparent);
    headers["x-lobster-session-id"] = json!(session_id);
    headers["x-lobster-turn-id"] = json!(trace_id);
    if let Some(last_user) = messages.last() {
        let truncated: String = last_user.trim().chars().take(200).collect();
        let encoded = upstream::query(&truncated);
        if !encoded.is_empty() {
            headers["x-lobster-user-message"] = json!(encoded);
        }
    }
    account::validate_current(&account)?;
    let response = http::open(
        "POST",
        &format!("{}/api/proxy/v1/chat/completions", upstream::API),
        headers,
        Some(&payload),
    )
    .map_err(upstream::transport)?;
    if !(200..300).contains(&response.status) {
        upstream::read_json(response)?;
        return Err(Error::http(502, "LobsterAI 对话请求未成功"));
    }
    let mut output = Output::new(account);
    match output.consume(response) {
        Ok(()) => Ok(()),
        Err(error) if output.started => {
            sdk::stream_event(&errors::stream_event(&error))?;
            Err(error)
        }
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use super::{Output, StreamSink};
    use agent2api_wasm_sdk::{json, Error, Result, Value};
    use std::collections::VecDeque;

    #[derive(Default)]
    struct TestSink {
        heads: Vec<u16>,
        chunks: Vec<String>,
    }

    impl StreamSink for TestSink {
        fn validate(&self, _account: &Value) -> Result<()> {
            Ok(())
        }

        fn head(&mut self, status: u16) -> Result<()> {
            self.heads.push(status);
            Ok(())
        }

        fn bytes(&mut self, bytes: &[u8]) -> Result<()> {
            self.chunks.push(String::from_utf8_lossy(bytes).into_owned());
            Ok(())
        }
    }

    fn run_sse(reads: Vec<Result<Option<Vec<u8>>>>) -> (Output<TestSink>, Result<()>) {
        let mut queue = VecDeque::from(reads);
        let mut output = Output::with_sink(json!({}), TestSink::default());
        let result = output.consume_sse(|| queue.pop_front().unwrap_or(Ok(None)));
        (output, result)
    }

    #[test]
    fn eof_after_finish_reason_and_trailing_usage_emits_done() {
        let sse = concat!(
            "data:{\"choices\":[{\"delta\":{\"content\":\"助手。\",\"role\":\"assistant\"},\"index\":0}],\"model\":\"MiniMax-M3\",\"object\":\"chat.completion.chunk\"}\n\n",
            "data:{\"choices\":[{\"delta\":{\"role\":\"assistant\"},\"finish_reason\":\"stop\",\"index\":0}],\"model\":\"MiniMax-M3\",\"object\":\"chat.completion.chunk\"}\n\n",
            "data:{\"base_resp\":{\"status_code\":0,\"status_msg\":\"\"},\"choices\":[],\"usage\":{\"completion_tokens\":41,\"completion_tokens_details\":{\"reasoning_tokens\":20},\"prompt_tokens\":202,\"total_tokens\":243}}\n\n",
        );
        let (output, result) = run_sse(vec![Ok(Some(sse.as_bytes().to_vec())), Ok(None)]);
        assert!(result.is_ok(), "unexpected error: {result:?}");
        assert!(output.started);
        assert!(output.finished);
        assert!(output.completed);
        assert_eq!(output.sink.heads, vec![200]);
        assert_eq!(output.sink.chunks.len(), 4);
        assert!(output.sink.chunks[2].contains("\"total_tokens\":243"));
        assert_eq!(output.sink.chunks[3], "data: [DONE]\n\n");
    }

    #[test]
    fn explicit_done_completes_without_duplicate() {
        let sse = concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"},\"finish_reason\":\"stop\",\"index\":0}]}\n\n",
            "data: [DONE]\n\n",
        );
        let (output, result) = run_sse(vec![Ok(Some(sse.as_bytes().to_vec())), Ok(None)]);
        assert!(result.is_ok(), "unexpected error: {result:?}");
        assert!(output.completed);
        let done_count = output
            .sink
            .chunks
            .iter()
            .filter(|chunk| chunk.as_str() == "data: [DONE]\n\n")
            .count();
        assert_eq!(done_count, 1);
    }

    #[test]
    fn eof_after_tool_calls_finish_reason_without_done_succeeds() {
        let sse = concat!(
            "data: {\"choices\":[{\"delta\":{\"role\":\"assistant\",\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"type\":\"function\",\"function\":{\"name\":\"lookup\",\"arguments\":\"{\\\"q\\\":\\\"ok\\\"}\"}}]},\"index\":0}]}\n\n",
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\",\"index\":0}]}\n\n",
        );
        let (output, result) = run_sse(vec![Ok(Some(sse.as_bytes().to_vec())), Ok(None)]);
        assert!(result.is_ok(), "unexpected error: {result:?}");
        assert!(output.completed);
        assert_eq!(output.sink.chunks.last().map(String::as_str), Some("data: [DONE]\n\n"));
    }

    #[test]
    fn eof_with_unterminated_trailing_usage_flushes_then_emits_done() {
        let sse = concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\",\"index\":0}]}\n\n",
            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":5,\"reasoning_tokens\":2,\"total_tokens\":15}}",
        );
        let (output, result) = run_sse(vec![Ok(Some(sse.as_bytes().to_vec())), Ok(None)]);
        assert!(result.is_ok(), "unexpected error: {result:?}");
        assert!(output.completed);
        assert_eq!(output.sink.chunks.len(), 3);
        assert!(output.sink.chunks[1].contains("\"completion_tokens_details\":{\"reasoning_tokens\":2}"));
        assert_eq!(output.sink.chunks[2], "data: [DONE]\n\n");
    }

    #[test]
    fn eof_mid_stream_without_finish_reason_or_done_fails_502() {
        let sse = "data: {\"choices\":[{\"delta\":{\"content\":\"partial\"},\"index\":0}]}\n\n";
        let (output, result) = run_sse(vec![Ok(Some(sse.as_bytes().to_vec())), Ok(None)]);
        let error = result.expect_err("mid-stream EOF must fail");
        assert_eq!(error.status, Some(502));
        assert!(error.message.contains("上游流提前中断"));
        assert!(output.started);
        assert!(!output.finished);
        assert!(!output.completed);
        assert!(!output.sink.chunks.iter().any(|chunk| chunk.contains("[DONE]")));
    }

    #[test]
    fn empty_stream_without_content_or_finish_reason_fails_502() {
        let (output, result) = run_sse(vec![Ok(None)]);
        let error = result.expect_err("empty stream must fail");
        assert_eq!(error.status, Some(502));
        assert!(!output.started);
        assert!(output.sink.heads.is_empty());

        let role_only = "data: {\"choices\":[{\"delta\":{\"role\":\"assistant\"},\"index\":0}]}\n\n";
        let (output, result) = run_sse(vec![Ok(Some(role_only.as_bytes().to_vec())), Ok(None)]);
        let error = result.expect_err("role-only stream without finish_reason must fail");
        assert_eq!(error.status, Some(502));
        assert!(!output.started);
        assert!(output.sink.heads.is_empty());
    }

    #[test]
    fn content_filter_and_safety_finish_reasons_are_rejected() {
        for reason in ["content_filter", "safety"] {
            let sse = format!(
                "data: {{\"choices\":[{{\"delta\":{{\"content\":\"hi\"}},\"finish_reason\":\"{reason}\",\"index\":0}}]}}\n\n"
            );
            let (output, result) = run_sse(vec![Ok(Some(sse.as_bytes().to_vec())), Ok(None)]);
            let error = result.expect_err("blocked finish_reason must fail");
            assert_eq!(error.status, Some(403));
            assert_eq!(error.code.as_deref(), Some("lobsterai_content"));
            assert!(!output.finished);
            assert!(!output.completed);
            assert!(!output.sink.chunks.iter().any(|chunk| chunk.contains("[DONE]")));
        }
    }

    #[test]
    fn transport_error_after_finish_reason_is_not_masked() {
        let sse = "data: {\"choices\":[{\"delta\":{\"content\":\"done\"},\"finish_reason\":\"stop\",\"index\":0}]}\n\n";
        let (output, result) = run_sse(vec![
            Ok(Some(sse.as_bytes().to_vec())),
            Err(Error::http(502, "network reset")),
        ]);
        let error = result.expect_err("transport error must not be swallowed");
        assert_eq!(error.status, Some(502));
        assert_eq!(error.message, "network reset");
        assert!(!output.completed);
        assert!(!output.sink.chunks.iter().any(|chunk| chunk.contains("[DONE]")));
    }
}
