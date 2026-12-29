//! Trae SSE保留event名称与多行data；通用SDK解码器不保留event，不能用于本家error/done门。
//! 大小受限，核心事件坏JSON明确失败；非对象与嵌套非对象事件安全跳过，error/done门不放行。

use super::{errors, util};
use agent2api_wasm_sdk::{json, Error, Result, Value};

pub enum Event {
    Output {
        text: String,
        reasoning: String,
        tools: Option<Value>,
    },
    Metadata {
        session_id: String,
    },
    Usage(Value),
    Done {
        reason: String,
        usage: Option<Value>,
    },
    Error(Error),
    Other,
}

fn finish_reason(value: &Value) -> String {
    let text =
        util::text(value, &["finish_reason", "stop_reason", "finishReason"]).to_ascii_lowercase();
    match text.as_str() {
        "max_tokens" | "max_output_tokens" | "max_length" => "length".into(),
        "sensitive" => "content_filter".into(),
        "" => "stop".into(),
        _ => text,
    }
}

fn event_name(value: &str) -> String {
    let mut out = String::new();
    let mut lower_or_digit = false;
    for ch in value.chars() {
        if ch.is_ascii_alphanumeric() {
            if ch.is_ascii_uppercase() && lower_or_digit {
                out.push('_');
            }
            out.push(ch.to_ascii_lowercase());
            lower_or_digit = ch.is_ascii_lowercase() || ch.is_ascii_digit();
        } else {
            if !out.is_empty() && !out.ends_with('_') {
                out.push('_');
            }
            lower_or_digit = false;
        }
    }
    out.trim_matches('_').into()
}

fn is_core_event(event: &str) -> bool {
    matches!(
        event,
        "" | "output"
            | "message"
            | "delta"
            | "content"
            | "text"
            | "answer"
            | "chunk"
            | "output_delta"
            | "message_delta"
            | "token_usage"
            | "done"
            | "response_done"
            | "stream_done"
    )
}

fn non_object_done_reason(value: &Value) -> String {
    let Some(text) = value.as_str() else {
        return "stop".into();
    };
    match text.trim().to_ascii_lowercase().as_str() {
        "max_tokens" | "max_output_tokens" | "max_length" | "length" => "length".into(),
        "sensitive" | "content_filter" | "safety" => "content_filter".into(),
        "tool_calls" => "tool_calls".into(),
        "function_call" => "function_call".into(),
        _ => "stop".into(),
    }
}

fn non_object_error(value: &Value) -> Error {
    match value {
        Value::String(text) if !text.trim().is_empty() => {
            errors::upstream(200, &json!({ "message": text.trim() }))
        }
        Value::Number(number) => number
            .as_i64()
            .map(|code| errors::upstream(200, &json!({ "code": code })))
            .unwrap_or_else(|| errors::upstream(200, &Value::Null)),
        _ => errors::upstream(200, &Value::Null),
    }
}

fn parse(event: &str, data: &str) -> Result<Event> {
    let event = event_name(event);
    let data = data.trim();
    if data.is_empty() || data == "[DONE]" {
        return Ok(if event == "error" {
            Event::Error(errors::upstream(200, &Value::Null))
        } else if matches!(event.as_str(), "done" | "response_done" | "stream_done")
            || data == "[DONE]"
        {
            Event::Done {
                reason: "stop".into(),
                usage: None,
            }
        } else {
            Event::Other
        });
    }
    let mut parsed: Value = match serde_json::from_str(data) {
        Ok(value) => value,
        Err(_) if event == "error" => {
            return Ok(Event::Error(errors::upstream(
                200,
                &json!({ "message": data }),
            )));
        }
        Err(_) if !is_core_event(&event) => return Ok(Event::Other),
        Err(_) => return Err(Error::http(502, "Trae 流式事件不是有效 JSON")),
    };
    if let Some(inner) = parsed.as_str() {
        let nested = inner.trim();
        if nested.starts_with('{') {
            if let Ok(value) = serde_json::from_str::<Value>(nested) {
                parsed = value;
            }
        }
    }
    if !parsed.is_object() {
        return Ok(if event == "error" {
            Event::Error(non_object_error(&parsed))
        } else if matches!(event.as_str(), "done" | "response_done" | "stream_done") {
            Event::Done {
                reason: non_object_done_reason(&parsed),
                usage: None,
            }
        } else {
            Event::Other
        });
    }
    let kind = if event.is_empty() {
        event_name(&util::text(&parsed, &["event", "type"]))
    } else {
        event
    };
    if kind == "error" || errors::failed(&parsed) {
        return Ok(Event::Error(errors::upstream(200, &parsed)));
    }
    Ok(match kind.as_str() {
        "" | "output" | "message" | "delta" | "content" | "text" | "answer" | "chunk"
        | "output_delta" | "message_delta" => {
            let first = |fields: &[Option<&Value>]| {
                fields
                    .iter()
                    .flatten()
                    .filter_map(|v| v.as_str())
                    .find(|v| !v.is_empty())
                    .unwrap_or("")
                    .to_string()
            };
            Event::Output {
                text: first(&[
                    parsed.get("response"),
                    parsed.get("content"),
                    parsed.pointer("/delta/content"),
                    parsed.get("delta"),
                    parsed.get("text"),
                    parsed.get("message"),
                ]),
                reasoning: first(&[
                    parsed.get("reasoning_content"),
                    parsed.get("reasoning"),
                    parsed.pointer("/delta/reasoning_content"),
                    parsed.pointer("/delta/reasoning"),
                ]),
                tools: parsed
                    .get("tool_calls")
                    .or_else(|| parsed.pointer("/delta/tool_calls"))
                    .filter(|v| !v.is_null())
                    .cloned(),
            }
        }
        "metadata" => {
            let session_id = util::text(&parsed, &["session_id", "sessionId"]);
            if session_id.is_empty() {
                Event::Other
            } else {
                Event::Metadata { session_id }
            }
        }
        "token_usage" => Event::Usage(parsed.get("usage").cloned().unwrap_or(parsed)),
        "done" | "response_done" | "stream_done" => Event::Done {
            reason: finish_reason(&parsed),
            usage: parsed
                .get("usage")
                .filter(|value| value.is_object())
                .cloned(),
        },
        _ => Event::Other,
    })
}

#[derive(Default)]
pub struct Decoder {
    line: Vec<u8>,
    event: String,
    data: String,
    skip_lf: bool,
    bytes: usize,
}

impl Decoder {
    fn end_line(&mut self, out: &mut Vec<Event>) -> Result<()> {
        let bytes = std::mem::take(&mut self.line);
        let line =
            std::str::from_utf8(&bytes).map_err(|_| Error::http(502, "Trae SSE 不是有效 UTF-8"))?;
        if line.is_empty() {
            if !self.event.is_empty() || !self.data.is_empty() {
                out.push(parse(&self.event, &self.data).unwrap_or_else(Event::Error));
            }
            self.event.clear();
            self.data.clear();
            self.bytes = 0;
        } else if let Some(event) = line.strip_prefix("event:") {
            self.event = event.trim().into();
        } else if let Some(data) = line.strip_prefix("data:") {
            if !self.data.is_empty() {
                self.data.push('\n');
            }
            self.data.push_str(data.strip_prefix(' ').unwrap_or(data));
        }
        Ok(())
    }

    pub fn push(&mut self, input: &[u8]) -> Result<Vec<Event>> {
        let mut events = Vec::new();
        for byte in input {
            if self.skip_lf {
                self.skip_lf = false;
                if *byte == b'\n' {
                    continue;
                }
            }
            self.bytes = self.bytes.saturating_add(1);
            if self.bytes > 1024 * 1024 {
                events.push(Event::Error(Error::http(
                    502,
                    "Trae 单个流式事件超过大小限制",
                )));
                self.line.clear();
                self.event.clear();
                self.data.clear();
                self.bytes = 0;
                break;
            }
            if matches!(*byte, b'\r' | b'\n') {
                if let Err(error) = self.end_line(&mut events) {
                    events.push(Event::Error(error));
                    break;
                }
                self.skip_lf = *byte == b'\r';
            } else {
                self.line.push(*byte);
            }
            // 正常终态之后的同分片噪音不覆盖已确认完成。
            if matches!(events.last(), Some(Event::Done { .. })) {
                break;
            }
        }
        Ok(events)
    }

    pub fn finish(&mut self) -> Result<Vec<Event>> {
        let mut events = Vec::new();
        if !self.line.is_empty() {
            self.end_line(&mut events)?;
        }
        self.end_line(&mut events)?;
        Ok(events)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skips_non_object_and_invalid_nested_string_events_without_502() {
        for data in [
            r#""plain text""#,
            r#""[1,2]""#,
            r#""null""#,
            r#""123""#,
            r#""{bad json""#,
            "[1,2]",
            "null",
            "123",
            "true",
        ] {
            for event in ["", "output", "metadata", "progress_notice"] {
                let parsed = parse(event, data).expect("不应以 502 中断");
                assert!(
                    matches!(parsed, Event::Other),
                    "event={event:?} data={data} 应安全跳过"
                );
            }
        }
    }

    #[test]
    fn parses_valid_nested_json_object_event() {
        let parsed = parse("output", r#""{\"response\":\"你好\",\"reasoning\":\"思考中\"}""#)
            .expect("合法嵌套 JSON 对象应正常解析");
        match parsed {
            Event::Output {
                text,
                reasoning,
                tools,
            } => {
                assert_eq!(text, "你好");
                assert_eq!(reasoning, "思考中");
                assert!(tools.is_none());
            }
            _ => panic!("期望解析为 Output"),
        }
    }

    #[test]
    fn preserves_error_and_done_gates_for_non_object_payloads() {
        match parse("error", r#""context length exceeded""#).expect("error 不应返回 Err") {
            Event::Error(err) => {
                assert_eq!(err.status, Some(413));
                assert_eq!(err.code.as_deref(), Some("trae_input_too_large"));
            }
            _ => panic!("期望解析为 Error"),
        }

        match parse("error", r#""{bad json""#).expect("error 坏嵌套不应静默跳过") {
            Event::Error(err) => {
                assert_eq!(err.status, Some(502));
                assert_eq!(err.code.as_deref(), Some("trae_upstream"));
            }
            _ => panic!("期望解析为 Error"),
        }

        match parse("error", r#""{\"code\":4011,\"message\":\"too fast\"}""#)
            .expect("嵌套业务错误应正常识别")
        {
            Event::Error(err) => {
                assert_eq!(err.status, Some(429));
                assert_eq!(err.upstream_code, Some(4011));
                assert_eq!(err.code.as_deref(), Some("trae_rate_limited"));
            }
            _ => panic!("期望解析为限流 Error"),
        }

        match parse("error", "plain upstream failure").expect("纯文本 error 应保留 Error 门") {
            Event::Error(err) => {
                assert_eq!(err.status, Some(502));
                assert_eq!(err.code.as_deref(), Some("trae_upstream"));
            }
            _ => panic!("期望解析为 Error"),
        }

        match parse("done", r#""ok""#).expect("非对象 done 应正常结束") {
            Event::Done { reason, usage } => {
                assert_eq!(reason, "stop");
                assert!(usage.is_none());
            }
            _ => panic!("期望解析为 Done"),
        }

        match parse("done", r#""sensitive""#).expect("敏感内容结束原因应保留") {
            Event::Done { reason, .. } => assert_eq!(reason, "content_filter"),
            _ => panic!("期望解析为 Done"),
        }
    }

    #[test]
    fn auxiliary_non_json_skipped_while_core_bad_json_fails() {
        assert!(matches!(
            parse("ping", "pong").expect("辅助心跳事件不应中断流"),
            Event::Other
        ));
        match parse("output", "{truncated") {
            Err(err) => assert_eq!(err.status, Some(502)),
            Ok(_) => panic!("核心事件损坏 JSON 应明确失败"),
        }
    }

    #[test]
    fn decoder_continues_stream_across_nested_noise_events() {
        let stream = concat!(
            "event: output\ndata: {\"response\":\"第一段\"}\n\n",
            "data: \"plain heartbeat\"\n\n",
            "data: \"{bad json\"\n\n",
            "event: output\ndata: \"{\\\"response\\\":\\\"第二段\\\"}\"\n\n",
            "event: done\ndata: {\"finish_reason\":\"stop\"}\n\n",
        );
        let mut decoder = Decoder::default();
        let events = decoder.push(stream.as_bytes()).expect("解码不应失败");
        let mut texts = Vec::new();
        let mut done = false;
        for event in events {
            match event {
                Event::Output { text, .. } => texts.push(text),
                Event::Done { reason, .. } => {
                    assert_eq!(reason, "stop");
                    done = true;
                }
                Event::Other | Event::Metadata { .. } => {}
                Event::Error(err) => panic!("流中不应出现错误: {}", err.message),
                Event::Usage(_) => {}
            }
        }
        assert_eq!(texts, vec!["第一段", "第二段"]);
        assert!(done);
    }

    #[test]
    fn parses_metadata_session_id_without_treating_empty_as_metadata() {
        match parse("metadata", r#"{"session_id":"sess-123","prompt_cache_pool_record":null}"#)
            .expect("metadata 应正常解析")
        {
            Event::Metadata { session_id } => assert_eq!(session_id, "sess-123"),
            _ => panic!("期望解析为 Metadata"),
        }
        assert!(matches!(
            parse("metadata", r#"{"prompt_cache_pool_record":null}"#)
                .expect("无 session_id 的 metadata 应回退 Other"),
            Event::Other
        ));
    }
}
