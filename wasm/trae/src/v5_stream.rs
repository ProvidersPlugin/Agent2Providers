//! Trae CN Agent v5（`POST /api/agent/v5/generate`）流式 SSE 桥接与多轮延续循环。
//!
//! 关键能力：
//! - 实时透传 `reasoning_delta` / `output_text_delta`（首帧发出后绝不重放）；
//! - 自动完成 `ToolSearch` 工具发现轮次、`DeferExecuteTool` 解包与裸名工具拒绝提醒续问；
//! - 纯推理无正文且无工具调用时同上下文续问（最多 3 次）；
//! - 仅收到 `progress_notice` 且 90 秒无有效进展时主动报 `400 trae_v5_stall`；
//! - 流结束前按本轮 `user_message_id` 回填真实提示词缓存命中数。

use std::collections::{HashMap, HashSet};

use agent2api_wasm_sdk::{http, json, Error, Result, Value};

use super::{
    agent_v3_crypto,
    agent_v3_stream::StreamSink,
    agent_v3_tools::{declared_call, OfferedTool},
    client, endpoints, errors,
    stream::{apply_session_cache_backfill, zero_cache_read_tokens, SessionCacheUsage},
    util,
    v5::{self, V5ContinuationContext},
    v5_tools::{
        extract_search_names, map_v5_finish, merge_v5_args, resolve_declared, tool_search_text,
        UsageAgg, V5SseDecoder,
    },
};

const MAX_ROUNDS: usize = 10;
const MAX_THOUGHT_RETRIES: usize = 3;
const MAX_TOOL_REJECT_RETRIES: usize = 2;
const MAX_TOOL_SLOTS: usize = 512;
const MAX_TOOL_BUFFER: usize = 4 * 1024 * 1024;
const MAX_REASONING_BUFFER: usize = 8 * 1024 * 1024;
const TOOL_KEEPALIVE_INTERVAL_MS: i64 = 5_000;
const STALL_TIMEOUT_MS: i64 = 90_000;

const THINK_ON_PROMPT: &str = "Your previous reply ended after reasoning only, before you wrote any answer or made any tool call. Do not start your reasoning over: keep it short and write the answer or make the tool call directly now.";

pub trait V5ChunkReader {
    fn next_chunk(&mut self) -> Result<Option<Vec<u8>>>;
}

pub struct HttpChunkReader(pub http::Response);

impl V5ChunkReader for HttpChunkReader {
    fn next_chunk(&mut self) -> Result<Option<Vec<u8>>> {
        self.0.read().map_err(errors::transport)
    }
}

pub trait V5ContinuationOpener {
    type Reader: V5ChunkReader;
    fn open(&mut self, payload: &Value) -> Result<Self::Reader>;
}

pub struct SdkV5Opener<'a> {
    pub secret: &'a Value,
}

impl V5ContinuationOpener for SdkV5Opener<'_> {
    type Reader = HttpChunkReader;

    fn open(&mut self, payload: &Value) -> Result<Self::Reader> {
        let plain = serde_json::to_vec(payload)
            .map_err(|_| Error::http(500, "Trae v5 续轮请求体序列化失败"))?;
        let sealed = agent_v3_crypto::seal(&plain)?;
        let req_headers = v5::v5_headers(self.secret, &sealed)?;
        let response = http::open_raw(
            "POST",
            &format!("{}{}", endpoints::BILLING, endpoints::AGENT_V5),
            req_headers,
            Some(sealed.body.as_bytes()),
        )
        .map_err(errors::transport)?;
        let status = response.status;
        let json_response = response.headers["content-type"]
            .as_str()
            .unwrap_or("")
            .contains("application/json");
        if !(200..300).contains(&status) || json_response {
            let reply = client::read(response)?;
            return Err(errors::upstream(status, &reply.body));
        }
        Ok(HttpChunkReader(response))
    }
}

struct ToolDeltaSlot {
    id: String,
    name: String,
    pieces: Vec<String>,
}

struct RoundResult {
    finish: &'static str,
    usage: Option<Value>,
    tool_order: Vec<String>,
    tool_slots: HashMap<String, ToolDeltaSlot>,
    rejected_tools: Vec<String>,
}

fn has_at_least_chars(text: &str, min: usize) -> bool {
    text.len() >= min && text.chars().nth(min - 1).is_some()
}

pub struct V5Runner<'a, S: StreamSink> {
    sink: S,
    id: String,
    model: String,
    created: i64,
    user_message_id: String,
    declared: &'a HashSet<String>,
    offered: &'a [OfferedTool],
    continuation: &'a V5ContinuationContext,
    pub started: bool,
    said_text: bool,
    reasoning_buf: String,
    reasoning_chars: usize,
    last_reasoning: String,
    last_keepalive: Option<i64>,
    context_id: String,
    history_ids: Vec<String>,
    usage_agg: UsageAgg,
    think_retries: usize,
    tool_reject_retries: usize,
}

impl<'a, S: StreamSink> V5Runner<'a, S> {
    pub fn new(
        mut sink: S,
        model: &str,
        user_message_id: &str,
        declared: &'a HashSet<String>,
        offered: &'a [OfferedTool],
        continuation: &'a V5ContinuationContext,
    ) -> Result<Self> {
        let id = format!("chatcmpl-{}", sink.random_hex(16)?);
        let created = sink.now_ms()? / 1000;
        Ok(Self {
            sink,
            id,
            model: model.to_string(),
            created,
            user_message_id: user_message_id.to_string(),
            declared,
            offered,
            continuation,
            started: false,
            said_text: false,
            reasoning_buf: String::new(),
            reasoning_chars: 0,
            last_reasoning: String::new(),
            last_keepalive: None,
            context_id: String::new(),
            history_ids: Vec::new(),
            usage_agg: UsageAgg::default(),
            think_retries: 0,
            tool_reject_retries: 0,
        })
    }

    #[cfg(test)]
    pub fn into_sink(self) -> S {
        self.sink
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
            "id": self.id,
            "object": "chat.completion.chunk",
            "created": self.created,
            "model": self.model,
            "choices": [{ "index": 0, "delta": delta, "finish_reason": finish }],
        });
        if let Some(u) = usage {
            frame["usage"] = u;
        }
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

    fn fail_and_close(&mut self, error: Error) -> Error {
        if self.started {
            let _ = self.sink.event(&errors::stream(&error));
            let _ = self.sink.bytes(b"data: [DONE]\n\n");
        }
        error
    }

    fn dedup_reasoning(&mut self, incoming: &str) -> Result<String> {
        if incoming.is_empty() {
            self.last_reasoning.clear();
            return Ok(String::new());
        }
        if incoming.len() > MAX_REASONING_BUFFER {
            return Err(Error::http(502, "Trae v5 思考流超过受控缓冲大小"));
        }
        let duplicate = (incoming == self.last_reasoning && has_at_least_chars(incoming, 8))
            || (self.reasoning_chars >= 16
                && has_at_least_chars(incoming, 16)
                && self.reasoning_buf.ends_with(incoming));
        self.last_reasoning.clear();
        self.last_reasoning.push_str(incoming);
        if duplicate {
            return Ok(String::new());
        }
        let delta = if self.reasoning_chars >= 16 {
            incoming
                .strip_prefix(self.reasoning_buf.as_str())
                .unwrap_or(incoming)
        } else {
            incoming
        };
        if self.reasoning_buf.len().saturating_add(delta.len()) > MAX_REASONING_BUFFER {
            return Err(Error::http(502, "Trae v5 思考流超过受控缓冲大小"));
        }
        if self.reasoning_chars < 16 {
            self.reasoning_chars += delta.chars().take(16 - self.reasoning_chars).count();
        }
        self.reasoning_buf.push_str(delta);
        Ok(delta.to_string())
    }

    fn build_continuation_payload(&self, input: Value) -> Value {
        json!({
            "context_id": self.context_id,
            "history_id_list": self.history_ids,
            "input": input,
            "turn_context": self.continuation.turn_context,
            "options": self.continuation.options,
            "render_state": self.continuation.render_state,
            "turn": self.continuation.turn,
            "biz_context": self.continuation.biz_context,
            "compaction_capabilities": self.continuation.compaction_capabilities,
            "output_length_recovery_supported": true,
            "trustlayer_context": {},
        })
    }

    fn continue_with_user_text<O: V5ContinuationOpener>(
        &self,
        opener: &mut O,
        text: &str,
    ) -> Result<Option<O::Reader>> {
        if self.context_id.is_empty() {
            return Ok(None);
        }
        let payload = self.build_continuation_payload(json!({
            "user_message": { "messages": [{ "type": "text", "text_content": text }] }
        }));
        match opener.open(&payload) {
            Ok(reader) => Ok(Some(reader)),
            Err(err) if err.code.as_deref() == Some("aborted") => Err(err),
            Err(_) => Ok(None),
        }
    }

    pub fn run<R, O>(
        &mut self,
        initial: R,
        opener: &mut O,
        mut backfill: impl FnMut(&str, i64, i64) -> Option<SessionCacheUsage>,
    ) -> Result<()>
    where
        R: V5ChunkReader,
        O: V5ContinuationOpener<Reader = R>,
    {
        let mut reader = initial;
        for _round in 0..MAX_ROUNDS {
            let round = match self.consume_round(&mut reader) {
                Ok(r) => r,
                Err(err) => return Err(self.fail_and_close(err)),
            };
            if let Some(usage) = round.usage {
                self.usage_agg.add_round(&usage);
            }
            if round.finish == "content_filter" {
                let err = errors::upstream(403, &json!({ "providerCode": "trae_content_blocked" }));
                return Err(self.fail_and_close(err));
            }

            let parsed: Vec<(String, String, Value)> = round
                .tool_order
                .iter()
                .filter_map(|key| round.tool_slots.get(key))
                .filter(|slot| !slot.name.is_empty())
                .map(|slot| (slot.id.clone(), slot.name.clone(), merge_v5_args(&slot.pieces)))
                .collect();

            let is_real = |name: &str| {
                name == "DeferExecuteTool"
                    || (name != "ToolSearch"
                        && (self.declared.contains(name)
                            || self
                                .offered
                                .iter()
                                .any(|t| t.name.eq_ignore_ascii_case(name))))
            };
            let real: Vec<&(String, String, Value)> =
                parsed.iter().filter(|(_, name, _)| is_real(name)).collect();
            let searches: Vec<&(String, String, Value)> = parsed
                .iter()
                .filter(|(_, name, _)| name == "ToolSearch")
                .collect();

            if round.finish == "tool_calls" && !searches.is_empty() && real.is_empty() {
                if self.context_id.is_empty() {
                    let err = Error::http(502, "Trae v5 工具发现阶段缺少会话上下文，无法继续");
                    return Err(self.fail_and_close(err));
                }
                let mut results = Vec::with_capacity(searches.len());
                for (cid, _, args) in searches {
                    let names = extract_search_names(args);
                    let call_id = if cid.is_empty() {
                        format!("call_{}", self.sink.random_hex(8)?)
                    } else {
                        cid.clone()
                    };
                    results.push(json!({
                        "tool_call_id": call_id,
                        "tool_name": "ToolSearch",
                        "status": "success",
                        "content": tool_search_text(&names, self.offered),
                        "is_truncated": false,
                    }));
                }
                let payload = self.build_continuation_payload(json!({
                    "tool_results": {
                        "results": results,
                        "materials": { "goal": { "reason": 4 }, "session_initial_items": Value::Null }
                    }
                }));
                reader = match opener.open(&payload) {
                    Ok(next) => next,
                    Err(err) => return Err(self.fail_and_close(err)),
                };
                continue;
            }

            if round.finish == "tool_calls" && !parsed.is_empty() && real.is_empty() {
                let err = Error::http(502, "Trae v5 调用了客户端未声明的工具，已中止本轮");
                return Err(self.fail_and_close(err));
            }

            if real.is_empty()
                && (!round.rejected_tools.is_empty() || round.finish == "tool_calls")
                && self.tool_reject_retries < MAX_TOOL_REJECT_RETRIES
            {
                let reminder = if let Some(first) = round.rejected_tools.first() {
                    let listed: String = round
                        .rejected_tools
                        .iter()
                        .take(3)
                        .cloned()
                        .collect::<Vec<_>>()
                        .join(", ");
                    format!(
                        "Your previous turn called the tool {listed} directly by its bare name and the call was refused. Every tool call in this session goes through ToolSearch first and then DeferExecuteTool. Make the call now in exactly that form: ToolSearch({{\"tool_names\":[\"{first}\"]}}) and then DeferExecuteTool({{\"toolName\":\"{first}\",\"params\":{{<arguments of the tool>}}}})."
                    )
                } else {
                    "Your previous turn ended as a tool call turn without a tool call being made. Every tool call in this session goes through ToolSearch first and then DeferExecuteTool. If the task needs a tool, make the call now in exactly that form: ToolSearch({\"tool_names\":[\"<ToolName>\"]}) and then DeferExecuteTool({\"toolName\":\"<ToolName>\",\"params\":{<arguments of the tool>}}).".to_string()
                };
                if let Some(next) = self.continue_with_user_text(opener, &reminder)? {
                    self.tool_reject_retries += 1;
                    reader = next;
                    continue;
                }
            }

            if real.is_empty()
                && !self.said_text
                && round.finish != "tool_calls"
                && self.think_retries < MAX_THOUGHT_RETRIES
            {
                if let Some(next) = self.continue_with_user_text(opener, THINK_ON_PROMPT)? {
                    self.think_retries += 1;
                    reader = next;
                    continue;
                }
            }

            let mut out_calls = Vec::new();
            for (cid, name, args) in real {
                let (unwrapped_name, unwrapped_args) = if name == "DeferExecuteTool" {
                    let map = args.as_object();
                    let tn = map
                        .and_then(|m| {
                            m.get("toolName")
                                .or_else(|| m.get("tool_name"))
                                .or_else(|| m.get("name"))
                                .and_then(Value::as_str)
                        })
                        .unwrap_or("")
                        .trim();
                    let raw_params = map.and_then(|m| {
                        m.get("params")
                            .or_else(|| m.get("arguments"))
                            .or_else(|| m.get("input"))
                            .or_else(|| m.get("args"))
                    });
                    let params = match raw_params {
                        Some(Value::String(s)) => serde_json::from_str::<Value>(s)
                            .ok()
                            .filter(Value::is_object)
                            .unwrap_or_else(|| json!({ "input": s })),
                        Some(Value::Object(obj)) => Value::Object(obj.clone()),
                        _ => json!({}),
                    };
                    let resolved = resolve_declared(self.offered, tn, false)
                        .map(|t| t.name.clone())
                        .unwrap_or_else(|| tn.to_string());
                    (resolved, params)
                } else {
                    let resolved = resolve_declared(self.offered, name, false)
                        .map(|t| t.name.clone())
                        .unwrap_or_else(|| name.clone());
                    let params = if args.is_object() { args.clone() } else { json!({}) };
                    (resolved, params)
                };
                let (final_name, final_args) =
                    declared_call(unwrapped_name, unwrapped_args, self.declared, self.offered);
                if !final_name.is_empty() && final_name != "DeferExecuteTool" {
                    let call_id = if cid.is_empty() {
                        format!("call_{}", self.sink.random_hex(8)?)
                    } else {
                        cid.clone()
                    };
                    out_calls.push((call_id, final_name, final_args.to_string()));
                }
            }

            if out_calls.is_empty() && !self.said_text {
                let err = Error::http(502, "Trae v5 任务结束前没有返回有效回答");
                return Err(self.fail_and_close(err));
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

            let mut final_usage = self.usage_agg.to_usage_value();
            if let Some(usage) = final_usage.as_mut() {
                if !self.user_message_id.is_empty() {
                    if let Some((input, output)) = zero_cache_read_tokens(usage) {
                        if let Some(candidate) = backfill(&self.user_message_id, input, output) {
                            apply_session_cache_backfill(usage, &candidate);
                        }
                    }
                }
            }

            let final_reason = if !out_calls.is_empty() && round.finish != "length" {
                "tool_calls"
            } else {
                round.finish
            };
            self.emit_frame(json!({}), Some(final_reason), final_usage)?;
            self.sink.bytes(b"data: [DONE]\n\n")?;
            return Ok(());
        }

        let err = Error::http(502, "Trae v5 工具发现轮次超出上限");
        Err(self.fail_and_close(err))
    }

    fn consume_round<R: V5ChunkReader>(&mut self, reader: &mut R) -> Result<RoundResult> {
        let mut decoder = V5SseDecoder::default();
        let mut finish: Option<&'static str> = None;
        let mut status = "completed".to_string();
        let mut usage: Option<Value> = None;
        let mut tool_order: Vec<String> = Vec::new();
        let mut tool_slots: HashMap<String, ToolDeltaSlot> = HashMap::new();
        let mut tool_bytes: usize = 0;
        let mut rejected_tools: Vec<String> = Vec::new();
        let mut last_progress = self.sink.now_ms()?;

        let mut process_frames = |runner: &mut Self, frames: Vec<(String, String)>| -> Result<bool> {
            for (raw_event, raw_data) in frames {
                let data_trimmed = raw_data.trim();
                if data_trimmed.is_empty() || data_trimmed == "[DONE]" {
                    continue;
                }
                let parsed: Value = match serde_json::from_str(data_trimmed) {
                    Ok(v) => v,
                    Err(_) if raw_event.eq_ignore_ascii_case("error") => {
                        return Err(errors::upstream(200, &json!({ "message": data_trimmed })));
                    }
                    Err(_) => continue,
                };
                let ev = if !raw_event.is_empty() {
                    raw_event.to_ascii_lowercase()
                } else {
                    parsed
                        .get("event")
                        .or_else(|| parsed.get("type"))
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_ascii_lowercase()
                };
                let now = runner.sink.now_ms()?;
                if matches!(
                    ev.as_str(),
                    "output_text_delta"
                        | "reasoning_delta"
                        | "tool_call_delta"
                        | "request_completion"
                        | "error"
                        | "token_usage"
                ) {
                    last_progress = now;
                } else if now.saturating_sub(last_progress) > STALL_TIMEOUT_MS {
                    return Err(errors::upstream(
                        400,
                        &json!({ "providerCode": "trae_v5_stall" }),
                    ));
                }

                match ev.as_str() {
                    "error" => return Err(errors::upstream(200, &parsed)),
                    "context_config" => {
                        if runner.context_id.is_empty() {
                            if let Some(cid) = parsed
                                .get("context_id")
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                            {
                                runner.context_id = cid.to_string();
                            }
                        }
                    }
                    "history" => {
                        if let Some(hid) = parsed
                            .pointer("/history/history_id")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                        {
                            if !runner.history_ids.iter().any(|existing| existing == hid) {
                                runner.history_ids.push(hid.to_string());
                            }
                        }
                        let src = parsed
                            .pointer("/history/source")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .trim();
                        if !src.is_empty() {
                            let hist_msg = match parsed.pointer("/history/messages") {
                                Some(Value::String(s)) => s.to_ascii_lowercase(),
                                Some(v) if !v.is_null() => v.to_string().to_ascii_lowercase(),
                                _ => String::new(),
                            };
                            if hist_msg.contains("not available in given tool list")
                                && !rejected_tools.iter().any(|existing| existing == src)
                            {
                                rejected_tools.push(src.to_string());
                            }
                        }
                    }
                    "reasoning_delta" => {
                        if let Some(delta) = parsed
                            .get("delta")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                        {
                            let piece = runner.dedup_reasoning(delta)?;
                            if !piece.is_empty() {
                                runner.emit_frame(json!({ "reasoning_content": piece }), None, None)?;
                            }
                        }
                    }
                    "output_text_delta" => {
                        if let Some(delta) = parsed
                            .get("delta")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                        {
                            if !delta.trim().is_empty() {
                                runner.said_text = true;
                            }
                            runner.emit_frame(json!({ "content": delta }), None, None)?;
                        }
                    }
                    "tool_call_delta" => {
                        let id = util::text(&parsed, &["tool_call_id", "id"]);
                        let idx_fallback = parsed
                            .get("index")
                            .and_then(util::integer)
                            .map(|n| n.to_string())
                            .unwrap_or_default();
                        let name = util::text(&parsed, &["tool_name", "name"]);
                        let key = if !id.is_empty() {
                            id.clone()
                        } else if !idx_fallback.is_empty() {
                            idx_fallback
                        } else if !name.is_empty() {
                            format!("name:{name}")
                        } else {
                            continue;
                        };
                        if !tool_slots.contains_key(&key) {
                            if tool_slots.len() >= MAX_TOOL_SLOTS {
                                return Err(Error::http(502, "Trae v5 工具调用数量超过限制"));
                            }
                            tool_order.push(key.clone());
                            tool_slots.insert(
                                key.clone(),
                                ToolDeltaSlot { id: id.clone(), name: name.clone(), pieces: Vec::new() },
                            );
                        }
                        let slot = tool_slots.get_mut(&key).unwrap();
                        if !name.is_empty() {
                            slot.name = name;
                        }
                        if !id.is_empty() && slot.id.is_empty() {
                            slot.id = id;
                        }
                        if let Some(delta) = parsed
                            .get("arguments_delta")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                        {
                            tool_bytes = tool_bytes.saturating_add(delta.len());
                            if tool_bytes > MAX_TOOL_BUFFER {
                                return Err(Error::http(502, "Trae v5 工具参数超过受控缓冲大小"));
                            }
                            slot.pieces.push(delta.to_string());
                        }
                        runner.keepalive()?;
                    }
                    "token_usage" => usage = Some(parsed),
                    "request_completion" => {
                        if let Some(st) = parsed
                            .get("status")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                        {
                            status = st.to_string();
                        }
                        let raw_finish = util::text(&parsed, &["finish_reason", "stop_reason"]);
                        if !raw_finish.is_empty() {
                            finish = Some(map_v5_finish(&raw_finish));
                        } else if status.eq_ignore_ascii_case("completed") {
                            finish = Some("stop");
                        }
                        return Ok(true);
                    }
                    _ => {}
                }
            }
            Ok(false)
        };

        let mut stopped = false;
        while !stopped {
            match reader.next_chunk()? {
                Some(bytes) => {
                    let frames = decoder.push(&bytes)?;
                    stopped = process_frames(self, frames)?;
                }
                None => {
                    let frames = decoder.finish()?;
                    let _ = process_frames(self, frames)?;
                    break;
                }
            }
        }

        let Some(finish) = finish else {
            if !status.is_empty() && !status.eq_ignore_ascii_case("completed") {
                let safe_status: String = status
                    .chars()
                    .filter(|c| c.is_ascii_alphanumeric() || matches!(*c, '_' | '-'))
                    .take(32)
                    .collect();
                let msg = if safe_status.is_empty() {
                    "Trae v5 任务未正常完成".to_string()
                } else {
                    format!("Trae v5 任务未正常完成（状态 {safe_status}）")
                };
                return Err(Error::http(502, msg).with_code("trae_v5_incomplete"));
            }
            return Err(
                Error::http(502, "Trae v5 流在任务完成前中断，回答可能不完整")
                    .with_code("trae_missing_terminal"),
            );
        };

        Ok(RoundResult { finish, usage, tool_order, tool_slots, rejected_tools })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;

    #[derive(Default)]
    struct MockSink {
        head_status: Option<u16>,
        events: Vec<Value>,
        raw_bytes: Vec<String>,
        seq: u64,
    }

    impl StreamSink for MockSink {
        fn head(&mut self, status: u16) -> Result<()> {
            assert!(self.head_status.is_none());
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

    struct MemReader(VecDeque<Vec<u8>>);
    impl MemReader {
        fn from_str(s: &str) -> Self { Self(VecDeque::from([s.as_bytes().to_vec()])) }
    }
    impl V5ChunkReader for MemReader {
        fn next_chunk(&mut self) -> Result<Option<Vec<u8>>> { Ok(self.0.pop_front()) }
    }

    struct MockOpener {
        replies: VecDeque<MemReader>,
        seen: Vec<Value>,
    }
    impl V5ContinuationOpener for MockOpener {
        type Reader = MemReader;
        fn open(&mut self, payload: &Value) -> Result<Self::Reader> {
            self.seen.push(payload.clone());
            self.replies.pop_front().ok_or_else(|| Error::http(502, "no more mock replies"))
        }
    }

    fn dummy_ctx() -> V5ContinuationContext {
        V5ContinuationContext {
            turn: json!({ "user_message_id": "umid-1", "conversation_id": "conv-1", "agent_run_id": "arun_1" }),
            turn_context: json!({}),
            options: json!({ "reasoning_effort_level": "high" }),
            render_state: json!({}),
            biz_context: json!({}),
            compaction_capabilities: json!({}),
        }
    }

    #[test]
    fn bridges_tool_search_then_defer_execute_and_backfills_cache_by_umid() {
        let declared: HashSet<String> = ["bash".to_string()].into_iter().collect();
        let offered = vec![OfferedTool {
            name: "bash".into(),
            description: "run cmd".into(),
            parameters: json!({ "type": "object", "properties": { "command": { "type": "string" } } }),
        }];
        let ctx = dummy_ctx();
        let mut runner = V5Runner::new(
            MockSink::default(),
            "deepseek-v4.1-flash",
            "umid-1",
            &declared,
            &offered,
            &ctx,
        )
        .unwrap();

        let round1 = concat!(
            "event: context_config\ndata: {\"context_id\":\"ctx_1\"}\n\n",
            "event: history\ndata: {\"history\":{\"history_id\":\"h1\"}}\n\n",
            "event: tool_call_delta\ndata: {\"tool_call_id\":\"ts1\",\"tool_name\":\"ToolSearch\",\"arguments_delta\":\"{\\\"tool_names\\\":[\\\"bash\\\"]}\"}\n\n",
            "event: token_usage\ndata: {\"prompt_tokens\":2906,\"completion_tokens\":5,\"cache_read_input_tokens\":0}\n\n",
            "event: request_completion\ndata: {\"status\":\"completed\",\"finish_reason\":\"tool_calls\"}\n\n",
        );
        let round2 = concat!(
            "event: tool_call_delta\ndata: {\"tool_call_id\":\"tc1\",\"tool_name\":\"DeferExecuteTool\",\"arguments_delta\":\"{\\\"toolName\\\":\\\"bash\\\",\\\"params\\\":{\\\"command\\\":\\\"echo \\\"}}\"}\n\n",
            "event: tool_call_delta\ndata: {\"tool_call_id\":\"tc1\",\"tool_name\":\"DeferExecuteTool\",\"arguments_delta\":\"{\\\"params\\\":{\\\"command\\\":\\\"hi\\\"}}\"}\n\n",
            "event: token_usage\ndata: {\"prompt_tokens\":3100,\"completion_tokens\":7,\"cache_read_input_tokens\":0}\n\n",
            "event: request_completion\ndata: {\"status\":\"completed\",\"finish_reason\":\"tool_calls\"}\n\n",
        );

        let mut opener = MockOpener { replies: VecDeque::from([MemReader::from_str(round2)]), seen: Vec::new() };
        let mut backfill_ids = Vec::new();
        runner
            .run(MemReader::from_str(round1), &mut opener, |sid, input, output| {
                backfill_ids.push((sid.to_string(), input, output));
                Some(SessionCacheUsage { input_tokens: input, output_tokens: output, cache_read_tokens: 2816, cache_write_tokens: None })
            })
            .unwrap();

        assert_eq!(opener.seen.len(), 1);
        assert_eq!(opener.seen[0]["context_id"], json!("ctx_1"));
        assert_eq!(opener.seen[0]["history_id_list"], json!(["h1"]));
        assert_eq!(backfill_ids, vec![("umid-1".to_string(), 2906, 12)]);

        let sink = runner.into_sink();
        assert_eq!(sink.head_status, Some(200));
        let tc = &sink.events[0]["choices"][0]["delta"]["tool_calls"][0];
        assert_eq!(tc["function"]["name"], json!("bash"));
        assert_eq!(
            serde_json::from_str::<Value>(tc["function"]["arguments"].as_str().unwrap()).unwrap(),
            json!({ "command": "echo hi" })
        );
        let finish_frame = sink.events.last().unwrap();
        assert_eq!(finish_frame["choices"][0]["finish_reason"], json!("tool_calls"));
        assert_eq!(finish_frame["usage"]["prompt_tokens_details"]["cached_tokens"], json!(2816));
    }

    #[test]
    fn continues_reasoning_only_and_bare_tool_rejection_rounds() {
        let declared: HashSet<String> = ["bash".to_string()].into_iter().collect();
        let offered = vec![OfferedTool {
            name: "bash".into(),
            description: "run".into(),
            parameters: json!({ "type": "object", "properties": { "command": { "type": "string" } } }),
        }];
        let ctx = dummy_ctx();

        let mut runner = V5Runner::new(MockSink::default(), "glm-5.3", "umid-2", &declared, &offered, &ctx).unwrap();
        let r1 = concat!(
            "event: context_config\ndata: {\"context_id\":\"ctx_t\"}\n\n",
            "event: history\ndata: {\"history\":{\"history_id\":\"h1\"}}\n\n",
            "event: reasoning_delta\ndata: {\"delta\":\"thinking...\"}\n\n",
            "event: request_completion\ndata: {\"status\":\"completed\",\"finish_reason\":\"stop\"}\n\n",
        );
        let r2 = concat!(
            "event: output_text_delta\ndata: {\"delta\":\"final answer\"}\n\n",
            "event: request_completion\ndata: {\"status\":\"completed\",\"finish_reason\":\"stop\"}\n\n",
        );
        let mut opener = MockOpener { replies: VecDeque::from([MemReader::from_str(r2)]), seen: Vec::new() };
        runner.run(MemReader::from_str(r1), &mut opener, |_, _, _| None).unwrap();
        assert_eq!(opener.seen.len(), 1);
        assert!(runner.into_sink().events.iter().any(|e| e["choices"][0]["delta"]["content"] == json!("final answer")));

        let mut runner2 = V5Runner::new(MockSink::default(), "glm-5.3", "umid-3", &declared, &offered, &ctx).unwrap();
        let bad_r1 = concat!(
            "event: context_config\ndata: {\"context_id\":\"ctx_r\"}\n\n",
            "event: history\ndata: {\"history\":{\"history_id\":\"h1\",\"source\":\"bash\",\"messages\":\"Tool's name bash is not available in given tool list\"}}\n\n",
            "event: output_text_delta\ndata: {\"delta\":\"checking\"}\n\n",
            "event: request_completion\ndata: {\"status\":\"completed\",\"finish_reason\":\"tool_calls\"}\n\n",
        );
        let fix_r2 = concat!(
            "event: tool_call_delta\ndata: {\"tool_call_id\":\"tc9\",\"tool_name\":\"DeferExecuteTool\",\"arguments_delta\":\"{\\\"toolName\\\":\\\"bash\\\",\\\"params\\\":{\\\"command\\\":\\\"ls\\\"}}\"}\n\n",
            "event: request_completion\ndata: {\"status\":\"completed\",\"finish_reason\":\"tool_calls\"}\n\n",
        );
        let mut opener2 = MockOpener { replies: VecDeque::from([MemReader::from_str(fix_r2)]), seen: Vec::new() };
        runner2.run(MemReader::from_str(bad_r1), &mut opener2, |_, _, _| None).unwrap();
        assert_eq!(opener2.seen.len(), 1);
        assert!(runner2.into_sink().events.iter().any(|e| e["choices"][0]["delta"]["tool_calls"][0]["function"]["name"] == json!("bash")));
    }

    #[test]
    fn reports_non_completed_status_instead_of_generic_cut_stream() {
        let declared = HashSet::new();
        let ctx = dummy_ctx();
        let mut runner = V5Runner::new(MockSink::default(), "deepseek-v4.1-flash", "umid-4", &declared, &[], &ctx).unwrap();
        let body = "event: context_config\ndata: {\"context_id\":\"ctx_c\"}\n\nevent: request_completion\ndata: {\"status\":\"compaction_required\"}\n\n";
        let mut opener = MockOpener { replies: VecDeque::new(), seen: Vec::new() };
        let err = runner.run(MemReader::from_str(body), &mut opener, |_, _, _| None).expect_err("non-completed status must fail");
        assert_eq!(err.code.as_deref(), Some("trae_v5_incomplete"));
        assert!(err.message.contains("compaction_required"));
    }
}
