//! Trae CN Agent v3（`create_agent_task`）SSE 解析与标准 OpenAI Chat SSE 输出。
//!
//! 关键不变量：
//! - 首帧（`stream_head(200)`）未发出前若遇到业务错误，直接返回 Err 不发 head，允许上层安全回退；
//! - 一旦发出 `stream_head(200)`，绝不重放；流中错误通过标准流内错误帧报告并结束；
//! - 收集所有 `tool_call` 分片并在终态统一合并、解包 `run_mcp` 与对齐客户端声明工具名；
//! - 多步 `token_usage` 通过 `turn_usage` 去重汇总，只在结束帧发给客户端，避免首帧重复计入；
//! - 未收到结束事件（`turn_completion` / `done` / `chat_done`）或无任何有效文本与工具调用必须报错。

use std::collections::{HashMap, HashSet};

use agent2api_wasm_sdk::{self as sdk, json, Error, Result, Value};

use super::{
    agent_v3_tools::{declared_call, merge_args, unwrap_call, OfferedTool},
    errors,
    stream::{
        apply_session_cache_backfill, normalize_usage, zero_cache_read_tokens, SessionCacheUsage,
    },
    text_tools::{TextToolCall, TextToolParser},
    util,
};

const MAX_EVENT_BYTES: usize = 1024 * 1024;
const MAX_TOOL_SLOTS: usize = 512;
const MAX_TOOL_BUFFER: usize = 4 * 1024 * 1024;
const MAX_REASONING_BUFFER: usize = 8 * 1024 * 1024;
const TOOL_KEEPALIVE_INTERVAL_MS: i64 = 5_000;

pub trait StreamSink {
    fn head(&mut self, status: u16) -> Result<()>;
    fn event(&mut self, value: &Value) -> Result<()>;
    fn bytes(&mut self, data: &[u8]) -> Result<()>;
    fn now_ms(&mut self) -> Result<i64>;
    fn random_hex(&mut self, count: usize) -> Result<String>;
}

pub struct SdkSink;

impl StreamSink for SdkSink {
    fn head(&mut self, status: u16) -> Result<()> { sdk::stream_head(status) }
    fn event(&mut self, value: &Value) -> Result<()> { sdk::stream_event(value) }
    fn bytes(&mut self, data: &[u8]) -> Result<()> { sdk::stream_bytes(data) }
    fn now_ms(&mut self) -> Result<i64> { util::now() }
    fn random_hex(&mut self, count: usize) -> Result<String> { util::random_hex(count) }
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

fn map_finish_reason(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "end_turn" | "stop" => Some("stop"),
        "tool_use" | "tool_calls" => Some("tool_calls"),
        "max_tokens" | "max_output_tokens" | "max_length" | "length" => Some("length"),
        "content_filter" | "sensitive" | "safety" => Some("content_filter"),
        _ => None,
    }
}

/// 合并 agent-v3 单轮中多次模型调用上报的 `token_usage`：
/// - 连续相同 `prompt_tokens` 的重复快照去重（仅保留后一条）；
/// - 若存在多步调用，`prompt_tokens` 及缓存命中取第一步（避免中间输出被重复算作输入），
///   `completion_tokens` 与 `reasoning_tokens` 对所有步骤求和，`total_tokens = first.prompt + sum(completion)`。
pub fn turn_usage(calls: &[Value]) -> Option<Value> {
    if calls.is_empty() {
        return None;
    }
    let mut each: Vec<&Value> = Vec::with_capacity(calls.len());
    for (idx, current) in calls.iter().enumerate() {
        let cur_prompt = current.get("prompt_tokens").and_then(util::integer);
        let next_prompt = calls
            .get(idx + 1)
            .and_then(|next| next.get("prompt_tokens").and_then(util::integer));
        if cur_prompt.is_some() && cur_prompt == next_prompt {
            continue;
        }
        each.push(current);
    }
    if each.len() < 2 {
        return each.first().map(|v| (*v).clone());
    }
    let mut out = each[0].clone();
    if let Some(map) = out.as_object_mut() {
        map.remove("completion_tokens_details");
        map.remove("output_tokens_details");
        map.remove("reasoning_tokens");
    }
    let first_prompt = out
        .get("prompt_tokens")
        .and_then(util::integer)
        .unwrap_or(0);
    let written: i64 = each
        .iter()
        .filter_map(|u| u.get("completion_tokens").and_then(util::integer))
        .fold(0i64, i64::saturating_add);
    let thought: i64 = each
        .iter()
        .filter_map(|u| {
            u.pointer("/completion_tokens_details/reasoning_tokens")
                .or_else(|| u.get("reasoning_tokens"))
                .and_then(util::integer)
        })
        .fold(0i64, i64::saturating_add);

    out["completion_tokens"] = json!(written);
    out["total_tokens"] = json!(first_prompt.saturating_add(written));
    if thought > 0 {
        out["completion_tokens_details"] = json!({ "reasoning_tokens": thought });
    }
    Some(out)
}

#[derive(Default)]
struct RawSseDecoder {
    line: Vec<u8>,
    event: String,
    data: String,
    skip_lf: bool,
    bytes: usize,
}

impl RawSseDecoder {
    fn end_line(&mut self, out: &mut Vec<(String, String)>) -> Result<()> {
        let bytes = std::mem::take(&mut self.line);
        let line = std::str::from_utf8(&bytes)
            .map_err(|_| Error::http(502, "Trae Agent v3 SSE 不是有效 UTF-8"))?;
        if line.is_empty() {
            if !self.event.is_empty() || !self.data.is_empty() {
                out.push((
                    std::mem::take(&mut self.event),
                    std::mem::take(&mut self.data),
                ));
            }
            self.bytes = 0;
        } else if let Some(ev) = line.strip_prefix("event:") {
            self.event = ev.trim().to_string();
        } else if let Some(d) = line.strip_prefix("data:") {
            if !self.data.is_empty() {
                self.data.push('\n');
            }
            self.data.push_str(d.strip_prefix(' ').unwrap_or(d));
        }
        Ok(())
    }

    fn push(&mut self, input: &[u8]) -> Result<Vec<(String, String)>> {
        let mut frames = Vec::new();
        for &byte in input {
            if self.skip_lf {
                self.skip_lf = false;
                if byte == b'\n' {
                    continue;
                }
            }
            self.bytes = self.bytes.saturating_add(1);
            if self.bytes > MAX_EVENT_BYTES {
                return Err(Error::http(502, "Trae Agent v3 单个流式事件超过大小限制"));
            }
            if matches!(byte, b'\r' | b'\n') {
                self.end_line(&mut frames)?;
                self.skip_lf = byte == b'\r';
            } else {
                self.line.push(byte);
            }
        }
        Ok(frames)
    }

    fn finish(&mut self) -> Result<Vec<(String, String)>> {
        let mut frames = Vec::new();
        if !self.line.is_empty() {
            self.end_line(&mut frames)?;
        }
        self.end_line(&mut frames)?;
        Ok(frames)
    }
}

struct V3ToolSlot {
    id: String,
    name: String,
    pieces: Vec<Value>,
}

pub struct V3Stream<'a, S: StreamSink> {
    sink: S,
    id: String,
    model: String,
    created: i64,
    task_session_id: String,
    declared: &'a HashSet<String>,
    offered: &'a [OfferedTool],
    decoder: RawSseDecoder,
    pub started: bool,
    pub failure: Option<Error>,
    done: bool,
    completed: Option<bool>,
    finish_reason: String,
    has_text: bool,
    reasoning_buf: String,
    reasoning_chars: usize,
    last_keepalive: Option<i64>,
    tool_order: Vec<String>,
    tool_slots: HashMap<String, V3ToolSlot>,
    tool_bytes: usize,
    text_tools: TextToolParser,
    text_calls: Vec<TextToolCall>,
    usage_calls: Vec<Value>,
    ended: bool,
}

impl<'a, S: StreamSink> V3Stream<'a, S> {
    pub fn new(
        mut sink: S,
        model: &str,
        task_session_id: &str,
        declared: &'a HashSet<String>,
        offered: &'a [OfferedTool],
    ) -> Result<Self> {
        let id = format!("chatcmpl-{}", sink.random_hex(16)?);
        let created = sink.now_ms()? / 1000;
        let text_tools = if declared.is_empty() && offered.is_empty() {
            TextToolParser::disabled()
        } else {
            let mut allowed = Vec::with_capacity(declared.len() + offered.len() + 1);
            allowed.push("run_mcp".to_string());
            for name in declared {
                allowed.push(name.clone());
            }
            for tool in offered {
                allowed.push(tool.name.clone());
            }
            TextToolParser::new(allowed)
        };
        Ok(Self {
            sink, id, model: model.to_string(), created,
            task_session_id: task_session_id.to_string(), declared, offered,
            decoder: RawSseDecoder::default(), started: false, failure: None,
            done: false, completed: None, finish_reason: String::new(), has_text: false,
            reasoning_buf: String::new(), reasoning_chars: 0,
            last_keepalive: None, tool_order: Vec::new(), tool_slots: HashMap::new(),
            tool_bytes: 0, text_tools, text_calls: Vec::new(), usage_calls: Vec::new(),
            ended: false,
        })
    }

    #[cfg(test)]
    pub fn into_sink(self) -> S {
        self.sink
    }

    pub fn should_stop_early(&self) -> bool {
        self.failure.is_some()
    }

    fn ensure_head(&mut self) -> Result<()> {
        if !self.started {
            self.sink.head(200)?;
            self.started = true;
        }
        Ok(())
    }

    fn emit_frame(&mut self, delta: Value, finish: Option<&str>, usage: Option<Value>) -> Result<()> {
        let mut frame = json!({
            "id": self.id, "object": "chat.completion.chunk", "created": self.created,
            "model": self.model, "choices": [{ "index": 0, "delta": delta, "finish_reason": finish }],
        });
        if let Some(u) = usage { frame["usage"] = u; }
        self.ensure_head()?;
        self.last_keepalive = None;
        self.sink.event(&frame)
    }

    fn keepalive(&mut self) -> Result<()> {
        if !self.started {
            self.ensure_head()?;
            self.sink.bytes(b": keepalive\n\n")?;
            self.last_keepalive = Some(self.sink.now_ms()?);
            return Ok(());
        }
        let now = self.sink.now_ms()?;
        match self.last_keepalive {
            None => self.last_keepalive = Some(now),
            Some(last) if now.saturating_sub(last) >= TOOL_KEEPALIVE_INTERVAL_MS => {
                self.sink.bytes(b": keepalive\n\n")?;
                self.last_keepalive = Some(now);
            }
            Some(_) => {}
        }
        Ok(())
    }

    pub fn fail(&mut self, error: Error) -> Result<()> {
        if self.failure.is_none() {
            if self.started {
                let _ = self.sink.event(&errors::stream(&error));
            }
            self.failure = Some(error);
        }
        Ok(())
    }

    fn dedup_reasoning(&mut self, incoming: &str) -> Result<String> {
        if incoming.is_empty() {
            return Ok(String::new());
        }
        if incoming.len() > MAX_REASONING_BUFFER {
            return Err(Error::http(502, "Trae Agent v3 思考流超过受控缓冲大小"));
        }
        // 只处理真正的累计快照：已累计足够长（>=16 字符）且 incoming 以整个已累计缓冲为前缀。
        // 完全等于累计缓冲 → 整段重发，返回空；更长 → 只发送新增后缀；
        // 其它任何情况都按普通 delta 原样透传，不再用“等于上一块(>=8字符)”或
        // “累计尾部后缀(>=16字符)”猜测重复，避免误删模型合法的重复思考。
        let delta = if self.reasoning_chars >= 16
            && incoming.starts_with(self.reasoning_buf.as_str())
        {
            &incoming[self.reasoning_buf.len()..]
        } else {
            incoming
        };
        if delta.is_empty() {
            return Ok(String::new());
        }
        if self.reasoning_buf.len().saturating_add(delta.len()) > MAX_REASONING_BUFFER {
            return Err(Error::http(502, "Trae Agent v3 思考流超过受控缓冲大小"));
        }
        if self.reasoning_chars < 16 {
            self.reasoning_chars += delta.chars().take(16 - self.reasoning_chars).count();
        }
        self.reasoning_buf.push_str(delta);
        Ok(delta.to_string())
    }

    fn apply_frame(&mut self, raw_event: &str, raw_data: &str) -> Result<()> {
        if self.failure.is_some() {
            return Ok(());
        }
        let ev = event_name(raw_event);
        let data = raw_data.trim();
        if data.is_empty() || data == "[DONE]" {
            if ev == "error" {
                self.fail(errors::upstream(200, &Value::Null))?;
            } else if matches!(ev.as_str(), "turn_completion" | "done" | "chat_done")
                || data == "[DONE]"
            {
                self.done = true;
            }
            return Ok(());
        }

        let mut parsed: Value = match serde_json::from_str(data) {
            Ok(v) => v,
            Err(_) if ev == "error" => {
                self.fail(errors::upstream(200, &json!({ "message": data })))?;
                return Ok(());
            }
            Err(_)
                if matches!(
                    ev.as_str(),
                    "thought" | "output" | "message" | "tool_call" | "token_usage"
                        | "turn_completion" | "done" | "chat_done"
                ) =>
            {
                self.fail(Error::http(502, "Trae Agent v3 流式事件不是有效 JSON"))?;
                return Ok(());
            }
            Err(_) => return Ok(()),
        };

        if let Some(inner) = parsed.as_str() {
            let trimmed = inner.trim();
            if trimmed.starts_with('{') {
                if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
                    parsed = v;
                }
            }
        }

        if !parsed.is_object() {
            if ev == "error" {
                let err_val = match &parsed {
                    Value::String(s) => json!({ "message": s }),
                    Value::Number(n) => json!({ "code": n }),
                    _ => Value::Null,
                };
                self.fail(errors::upstream(200, &err_val))?;
            } else if matches!(ev.as_str(), "turn_completion" | "done" | "chat_done") {
                self.done = true;
                if let Some(s) = parsed.as_str().and_then(map_finish_reason) {
                    self.finish_reason = s.to_string();
                }
            }
            return Ok(());
        }

        let has_content_keys = parsed.get("thought").is_some_and(|v| !v.is_null())
            || parsed.get("content").is_some_and(|v| !v.is_null())
            || parsed.get("response").is_some_and(|v| !v.is_null());

        if ev == "error" || (ev.is_empty() && !has_content_keys && errors::failed(&parsed)) {
            self.fail(errors::upstream(200, &parsed))?;
            return Ok(());
        }

        match ev.as_str() {
            "thought" | "output" | "message" => {
                let mut delta = serde_json::Map::new();
                if let Some(r) = parsed
                    .get("reasoning_content")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    let piece = self.dedup_reasoning(r)?;
                    if !piece.is_empty() {
                        delta.insert("reasoning_content".to_string(), Value::String(piece));
                    }
                }
                let text = if ev == "thought" {
                    parsed.get("thought").and_then(Value::as_str)
                } else {
                    parsed
                        .get("response")
                        .or_else(|| parsed.get("content"))
                        .and_then(Value::as_str)
                };
                let mut holding = false;
                if let Some(t) = text.filter(|s| !s.is_empty()) {
                    let out = self.text_tools.push(t)?;
                    if !out.text.is_empty() {
                        self.has_text = true;
                        delta.insert("content".to_string(), Value::String(out.text));
                    }
                    if !out.calls.is_empty() {
                        self.text_calls.extend(out.calls);
                        holding = true;
                    } else if out.holding_call {
                        holding = true;
                    }
                }
                if !delta.is_empty() {
                    self.emit_frame(Value::Object(delta), None, None)?;
                } else if holding {
                    self.keepalive()?;
                }
            }
            "tool_call" => {
                let id = util::text(&parsed, &["toolcall_id", "tool_call_id", "toolCallId"]);
                let name = util::text(&parsed, &["tool_name", "name"]);
                if id.is_empty() && name.is_empty() {
                    return Ok(());
                }
                let key = if !id.is_empty() {
                    id.clone()
                } else {
                    format!("name:{name}")
                };
                if !self.tool_slots.contains_key(&key) {
                    if self.tool_slots.len() >= MAX_TOOL_SLOTS {
                        self.fail(Error::http(502, "Trae Agent v3 工具调用数量超过限制"))?;
                        return Ok(());
                    }
                    let assigned_id = if id.is_empty() {
                        format!("call_{}", self.sink.random_hex(12)?)
                    } else {
                        id
                    };
                    self.tool_order.push(key.clone());
                    self.tool_slots.insert(
                        key.clone(),
                        V3ToolSlot {
                            id: assigned_id,
                            name: name.clone(),
                            pieces: Vec::new(),
                        },
                    );
                }
                let slot = self.tool_slots.get_mut(&key).unwrap();
                if !name.is_empty() {
                    slot.name = name;
                }
                if let Some(args) = parsed
                    .get("arguments")
                    .or_else(|| parsed.get("args"))
                    .filter(|v| !v.is_null() && v.as_str() != Some(""))
                {
                    let approx = match args {
                        Value::String(s) => s.len(),
                        other => other.to_string().len(),
                    };
                    self.tool_bytes = self.tool_bytes.saturating_add(approx);
                    if self.tool_bytes > MAX_TOOL_BUFFER {
                        self.fail(Error::http(502, "Trae Agent v3 工具参数超过受控缓冲大小"))?;
                        return Ok(());
                    }
                    slot.pieces.push(args.clone());
                }
                self.keepalive()?;
            }
            "token_usage" => {
                let src = parsed
                    .get("usage")
                    .filter(|v| v.is_object())
                    .unwrap_or(&parsed);
                if let Some(u) = normalize_usage(src) {
                    self.usage_calls.push(u);
                }
            }
            "turn_completion" | "done" | "chat_done" => {
                self.done = true;
                if let Some(c) = parsed.get("task_completion").and_then(Value::as_bool) {
                    self.completed = Some(c);
                }
                let raw_finish = util::text(&parsed, &["finish_reason", "stop_reason"]);
                if let Some(mapped) = map_finish_reason(&raw_finish) {
                    self.finish_reason = mapped.to_string();
                }
            }
            _ => {
                // task_created / model_config / agent_status / context_usage 等记账事件跳过
            }
        }
        Ok(())
    }

    pub fn push(&mut self, chunk: &[u8]) -> Result<()> {
        let frames = match self.decoder.push(chunk) {
            Ok(f) => f,
            Err(err) => {
                self.fail(err)?;
                return Ok(());
            }
        };
        for (ev, data) in frames {
            if let Err(err) = self.apply_frame(&ev, &data) {
                self.fail(err)?;
                return Ok(());
            }
            if self.failure.is_some() {
                return Ok(());
            }
        }
        Ok(())
    }

    pub fn finish(
        &mut self,
        mut backfill: impl FnMut(&str, i64, i64) -> Option<SessionCacheUsage>,
    ) -> Result<()> {
        if self.ended {
            return self.failure.clone().map_or(Ok(()), Err);
        }
        self.ended = true;

        if self.failure.is_none() {
            match self.decoder.finish() {
                Ok(frames) => {
                    for (ev, data) in frames {
                        if let Err(err) = self.apply_frame(&ev, &data) {
                            self.fail(err)?;
                            break;
                        }
                        if self.failure.is_some() {
                            break;
                        }
                    }
                }
                Err(err) => {
                    self.fail(err)?;
                }
            }
        }

        if let Some(err) = self.failure.clone() {
            if self.started {
                let _ = self.sink.bytes(b"data: [DONE]\n\n");
            }
            return Err(err);
        }

        if !self.done {
            let err = Error::http(502, "Trae Agent 任务未给出完成事件即中断，回答可能不完整")
                .with_code("trae_missing_terminal");
            self.fail(err.clone())?;
            if self.started {
                let _ = self.sink.bytes(b"data: [DONE]\n\n");
            }
            return Err(err);
        }

        if self.finish_reason == "content_filter" {
            let err = errors::upstream(403, &json!({ "providerCode": "trae_content_blocked" }));
            self.fail(err.clone())?;
            if self.started {
                let _ = self.sink.bytes(b"data: [DONE]\n\n");
            }
            return Err(err);
        }

        let tail = match self.text_tools.finish() {
            Ok(tail) => tail,
            Err(err) => {
                self.fail(err.clone())?;
                if self.started {
                    let _ = self.sink.bytes(b"data: [DONE]\n\n");
                }
                return Err(err);
            }
        };
        if !tail.text.is_empty() {
            self.has_text = true;
            self.emit_frame(json!({ "content": tail.text }), None, None)?;
        }
        self.text_calls.extend(tail.calls);

        let mut out_calls = Vec::new();
        for key in &self.tool_order {
            let Some(slot) = self.tool_slots.get(key) else {
                continue;
            };
            let merged = merge_args(&slot.pieces);
            let (unwrapped_name, unwrapped_args) =
                unwrap_call(&slot.name, merged, self.declared);
            let (final_name, final_args) =
                declared_call(unwrapped_name, unwrapped_args, self.declared, self.offered);
            if !final_name.is_empty() {
                out_calls.push((slot.id.clone(), final_name, final_args.to_string()));
            }
        }
        if out_calls.is_empty() {
            for call in std::mem::take(&mut self.text_calls) {
                let (unwrapped_name, unwrapped_args) =
                    unwrap_call(&call.name, call.arguments, self.declared);
                let (final_name, final_args) =
                    declared_call(unwrapped_name, unwrapped_args, self.declared, self.offered);
                if !final_name.is_empty()
                    && (self.declared.contains(&final_name)
                        || self
                            .offered
                            .iter()
                            .any(|t| t.name.eq_ignore_ascii_case(&final_name)))
                {
                    let call_id = format!("call_{}", self.sink.random_hex(12)?);
                    out_calls.push((call_id, final_name, final_args.to_string()));
                }
            }
        }

        if out_calls.is_empty() && self.text_tools.had_truncated_call() {
            let err = Error::http(502, "Trae Agent 工具调用在完成前被截断，未提交不完整调用");
            self.fail(err.clone())?;
            if self.started {
                let _ = self.sink.bytes(b"data: [DONE]\n\n");
            }
            return Err(err);
        }

        if out_calls.is_empty() && !self.has_text {
            let msg = if self.completed == Some(false) {
                "Trae Agent 任务未完成且未返回有效内容"
            } else {
                "Trae Agent 任务结束前没有返回有效回答"
            };
            let err = Error::http(502, msg);
            self.fail(err.clone())?;
            if self.started {
                let _ = self.sink.bytes(b"data: [DONE]\n\n");
            }
            return Err(err);
        }

        if !out_calls.is_empty() {
            let calls_json: Vec<Value> = out_calls
                .iter()
                .enumerate()
                .map(|(idx, (id, name, args))| {
                    json!({
                        "index": idx,
                        "id": id,
                        "type": "function",
                        "function": { "name": name, "arguments": args },
                    })
                })
                .collect();
            self.emit_frame(json!({ "tool_calls": calls_json }), None, None)?;
        }

        let mut final_usage = turn_usage(&self.usage_calls);
        if let Some(usage) = final_usage.as_mut() {
            if !self.task_session_id.is_empty() {
                if let Some((input, output)) = zero_cache_read_tokens(usage) {
                    if let Some(candidate) = backfill(&self.task_session_id, input, output) {
                        apply_session_cache_backfill(usage, &candidate);
                    }
                }
            }
        }

        let final_reason = if !out_calls.is_empty() && self.finish_reason != "length" {
            "tool_calls".to_string()
        } else if !self.finish_reason.is_empty() {
            self.finish_reason.clone()
        } else {
            "stop".to_string()
        };
        self.emit_frame(json!({}), Some(final_reason.as_str()), final_usage)?;
        self.sink.bytes(b"data: [DONE]\n\n")?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct MockSink {
        head_status: Option<u16>,
        events: Vec<Value>,
        raw_bytes: Vec<String>,
        seq: u64,
    }

    impl StreamSink for MockSink {
        fn head(&mut self, status: u16) -> Result<()> {
            assert!(self.head_status.is_none(), "stream_head 不应重复发送");
            self.head_status = Some(status);
            Ok(())
        }
        fn event(&mut self, value: &Value) -> Result<()> { self.events.push(value.clone()); Ok(()) }
        fn bytes(&mut self, data: &[u8]) -> Result<()> { self.raw_bytes.push(String::from_utf8_lossy(data).to_string()); Ok(()) }
        fn now_ms(&mut self) -> Result<i64> { Ok(1_766_724_000_000) }
        fn random_hex(&mut self, count: usize) -> Result<String> {
            self.seq += 1;
            let s = format!("{:0width$x}", self.seq, width = count * 2);
            Ok(s[s.len() - count * 2..].to_string())
        }
    }

    #[test]
    fn streams_reasoning_text_tool_calls_and_aggregates_multistep_usage() {
        let declared: HashSet<String> = ["read_file".to_string()].into_iter().collect();
        let offered = vec![OfferedTool {
            name: "read_file".into(),
            description: "Read".into(),
            parameters: json!({ "type": "object", "properties": { "path": { "type": "string" } }, "required": ["path"] }),
        }];
        let mut stream =
            V3Stream::new(MockSink::default(), "deepseek-v3.2", "task-sess-1", &declared, &offered)
                .unwrap();

        let sse = concat!(
            "event: task_created\ndata: {\"task_id\":\"t1\"}\n\n",
            "event: thought\ndata: {\"reasoning_content\":\"思考中\",\"thought\":\"先读文件\"}\n\n",
            "event: tool_call\ndata: {\"toolcall_id\":\"tc_1\",\"tool_name\":\"run_mcp\",\"arguments\":{\"server_name\":\"client\",\"tool_name\":\"client_read_file\",\"args\":\"{\\\"pa\"}}\n\n",
            "event: tool_call\ndata: {\"toolcall_id\":\"tc_1\",\"tool_name\":\"run_mcp\",\"arguments\":{\"args\":\"{\\\"path\\\":\\\"a.rs\\\"}\"}}\n\n",
            "event: token_usage\ndata: {\"prompt_tokens\":1000,\"completion_tokens\":20,\"cache_read_input_tokens\":800,\"reasoning_tokens\":10}\n\n",
            "event: token_usage\ndata: {\"prompt_tokens\":1000,\"completion_tokens\":20,\"cache_read_input_tokens\":800,\"reasoning_tokens\":10}\n\n",
            "event: token_usage\ndata: {\"prompt_tokens\":1050,\"completion_tokens\":35,\"reasoning_tokens\":5}\n\n",
            "event: turn_completion\ndata: {\"finish_reason\":\"tool_use\",\"task_completion\":true}\n\n",
        );

        stream.push(sse.as_bytes()).unwrap();
        stream.finish(|_, _, _| None).unwrap();
        assert!(stream.started);

        let sink = stream.into_sink();
        assert_eq!(sink.head_status, Some(200));
        // 帧 0：thought（reasoning + content）；帧 1：tool_calls；帧 2：finish + 汇总 usage
        assert_eq!(sink.events.len(), 3);
        assert_eq!(
            sink.events[0]["choices"][0]["delta"]["reasoning_content"],
            json!("思考中")
        );
        assert_eq!(
            sink.events[0]["choices"][0]["delta"]["content"],
            json!("先读文件")
        );
        assert!(sink.events[0].get("usage").is_none());

        let tc = &sink.events[1]["choices"][0]["delta"]["tool_calls"][0];
        assert_eq!(tc["id"], json!("tc_1"));
        assert_eq!(tc["function"]["name"], json!("read_file"));
        assert_eq!(tc["function"]["arguments"], json!("{\"path\":\"a.rs\"}"));

        assert_eq!(sink.events[2]["choices"][0]["finish_reason"], json!("tool_calls"));
        assert_eq!(sink.events[2]["usage"]["prompt_tokens"], json!(1000));
        assert_eq!(sink.events[2]["usage"]["completion_tokens"], json!(55));
        assert_eq!(sink.events[2]["usage"]["total_tokens"], json!(1055));
        assert_eq!(
            sink.events[2]["usage"]["completion_tokens_details"]["reasoning_tokens"],
            json!(15)
        );
        assert_eq!(
            sink.events[2]["usage"]["prompt_tokens_details"]["cached_tokens"],
            json!(800)
        );
        assert_eq!(sink.raw_bytes.last().map(String::as_str), Some("data: [DONE]\n\n"));
    }

    #[test]
    fn pre_stream_error_never_sends_head_and_allows_fallback() {
        let declared = HashSet::new();
        let mut stream =
            V3Stream::new(MockSink::default(), "deepseek-v3.2", "s1", &declared, &[]).unwrap();
        let sse = "event: error\ndata: {\"code\":4001,\"message\":\"config item is empty\"}\n\n";
        stream.push(sse.as_bytes()).unwrap();
        assert!(stream.should_stop_early());
        let err = stream.finish(|_, _, _| None).expect_err("应返回错误");
        assert_eq!(err.upstream_code, Some(4001));
        assert!(!stream.started);
        let sink = stream.into_sink();
        assert_eq!(sink.head_status, None);
        assert!(sink.events.is_empty());
    }

    #[test]
    fn rejects_stream_missing_turn_completion_or_empty_output() {
        let declared = HashSet::new();
        let mut incomplete =
            V3Stream::new(MockSink::default(), "m", "s1", &declared, &[]).unwrap();
        incomplete
            .push(b"event: thought\ndata: {\"thought\":\"partial\"}\n\n")
            .unwrap();
        let err = incomplete.finish(|_, _, _| None).expect_err("未完成流必须报错");
        assert_eq!(err.code.as_deref(), Some("trae_missing_terminal"));
        assert!(incomplete.started);

        let mut empty = V3Stream::new(MockSink::default(), "m", "s2", &declared, &[]).unwrap();
        empty
            .push(b"event: turn_completion\ndata: {\"task_completion\":false}\n\n")
            .unwrap();
        let err = empty.finish(|_, _, _| None).expect_err("空输出必须报错");
        assert_eq!(err.status, Some(502));
        assert!(!empty.started);
    }

    #[test]
    fn recovers_dsml_tool_calls_from_v3_text_stream() {
        let declared: HashSet<String> = ["read_file".to_string()].into_iter().collect();
        let offered = vec![OfferedTool {
            name: "read_file".into(),
            description: "Read".into(),
            parameters: json!({ "type": "object", "properties": { "path": { "type": "string" } }, "required": ["path"] }),
        }];
        let mut stream =
            V3Stream::new(MockSink::default(), "deepseek-v4.1-flash-1214", "s3", &declared, &offered)
                .unwrap();
        let dsml = "<｜｜DSML｜｜ calls><｜｜DSML｜｜ invoke name=\"run_mcp\"><｜｜DSML｜｜ parameter name=\"tool_name\" string=\"true\">client_read_file</｜｜DSML｜｜ parameter><｜｜DSML｜｜ parameter name=\"args\" string=\"false\">{\"path\":\"Cargo.toml\"}</｜｜DSML｜｜ parameter></｜｜DSML｜｜ invoke></｜｜DSML｜｜ calls>";
        let sse = format!(
            "event: thought\ndata: {}\n\nevent: turn_completion\ndata: {{\"finish_reason\":\"stop\",\"task_completion\":true}}\n\n",
            json!({ "thought": dsml })
        );
        stream.push(sse.as_bytes()).unwrap();
        stream.finish(|_, _, _| None).unwrap();
        let sink = stream.into_sink();
        let leaked: String = sink
            .events
            .iter()
            .filter_map(|e| e["choices"][0]["delta"]["content"].as_str())
            .collect();
        assert_eq!(leaked, "");
        let tc = sink
            .events
            .iter()
            .find_map(|e| e["choices"][0]["delta"]["tool_calls"].as_array())
            .expect("应还原为 tool_calls");
        assert_eq!(tc[0]["function"]["name"], json!("read_file"));
        assert_eq!(
            serde_json::from_str::<Value>(tc[0]["function"]["arguments"].as_str().unwrap()).unwrap(),
            json!({ "path": "Cargo.toml" })
        );
        assert_eq!(
            sink.events.last().unwrap()["choices"][0]["finish_reason"],
            json!("tool_calls")
        );
    }

    #[test]
    fn dedup_reasoning_preserves_legitimate_repeats_and_dedups_only_cumulative_snapshots() {
        let declared = HashSet::new();
        let mut stream = V3Stream::new(MockSink::default(), "m", "s", &declared, &[]).unwrap();
        let repeated = "这是一段合法重复的思考内容";
        assert_eq!(stream.dedup_reasoning(repeated).unwrap(), repeated);
        assert_eq!(stream.dedup_reasoning(repeated).unwrap(), repeated, "连续相同 >=8 字符不得被丢弃");

        let mut stream2 = V3Stream::new(MockSink::default(), "m", "s2", &declared, &[]).unwrap();
        let head = "0123456789abcdefghij";
        assert_eq!(stream2.dedup_reasoning(head).unwrap(), head);
        let suffix = &head[4..];
        assert_eq!(suffix.chars().count(), 16);
        assert_eq!(stream2.dedup_reasoning(suffix).unwrap(), suffix, "累计尾部重复 >=16 字符不得被丢弃");

        let mut stream3 = V3Stream::new(MockSink::default(), "m", "s3", &declared, &[]).unwrap();
        let base = "0123456789abcdef";
        assert_eq!(stream3.dedup_reasoning(base).unwrap(), base);
        let snapshot = format!("{base}延伸思考");
        assert_eq!(stream3.dedup_reasoning(&snapshot).unwrap(), "延伸思考", "累计快照扩展只发后缀");
        assert_eq!(stream3.dedup_reasoning(&snapshot).unwrap(), "", "整段快照重发应去重");
    }

}
