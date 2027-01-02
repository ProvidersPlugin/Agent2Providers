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
    text_tools::{TextToolCall, TextToolParser},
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
const MAX_TEXT_SEARCH_ROUNDS: usize = 3;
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
            return Err(errors::upstream_on("v5", status, &reply.body));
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
    text_calls: Vec<TextToolCall>,
    truncated_text_call: bool,
}

fn has_at_least_chars(text: &str, min: usize) -> bool {
    text.len() >= min && text.chars().nth(min - 1).is_some()
}

fn contains_ascii_ignore_case(haystack: &str, needle_lower: &str) -> bool {
    let h = haystack.as_bytes();
    let n = needle_lower.as_bytes();
    if n.is_empty() || h.len() < n.len() {
        return false;
    }
    h.windows(n.len()).any(|w| w.eq_ignore_ascii_case(n))
}

/// 零拷贝有界扫描 `history.messages` 中的工具拒绝提示，避免对兆级历史数组做全量 JSON 序列化与小写拷贝。
fn history_mentions_tool_rejected(value: Option<&Value>) -> bool {
    const NEEDLE: &str = "not available in given tool list";
    const MAX_SCAN_STR: usize = 256 * 1024;
    const MAX_LEAF_STR: usize = 8 * 1024;
    match value {
        Some(Value::String(s)) => s.len() <= MAX_SCAN_STR && contains_ascii_ignore_case(s, NEEDLE),
        Some(Value::Array(items)) if items.len() <= 32 => items.iter().any(|item| match item {
            Value::String(s) => s.len() <= MAX_LEAF_STR && contains_ascii_ignore_case(s, NEEDLE),
            Value::Object(obj) => ["content", "text", "message", "error"]
                .iter()
                .filter_map(|k| obj.get(*k).and_then(Value::as_str))
                .any(|s| s.len() <= MAX_LEAF_STR && contains_ascii_ignore_case(s, NEEDLE)),
            _ => false,
        }),
        Some(Value::Object(obj)) => ["content", "text", "message", "error"]
            .iter()
            .filter_map(|k| obj.get(*k).and_then(Value::as_str))
            .any(|s| s.len() <= MAX_LEAF_STR && contains_ascii_ignore_case(s, NEEDLE)),
        _ => false,
    }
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
    text_search_retries: usize,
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
            text_search_retries: 0,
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
        let mut payload = json!({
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
        });
        if self.continuation.after_compaction {
            payload["after_compaction"] = json!(true);
        }
        payload
    }

    fn open_user_text_continuation<O: V5ContinuationOpener>(
        &self,
        opener: &mut O,
        text: &str,
    ) -> Result<O::Reader> {
        if self.context_id.is_empty() {
            return Err(Error::http(502, "Trae v5 工具发现阶段缺少会话上下文，无法继续"));
        }
        let payload = self.build_continuation_payload(json!({
            "user_message": { "messages": [{ "type": "text", "text_content": text }] }
        }));
        opener.open(&payload)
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

            let native_parsed: Vec<(String, String, Value)> = round
                .tool_order
                .iter()
                .filter_map(|key| round.tool_slots.get(key))
                .filter(|slot| !slot.name.is_empty())
                .map(|slot| (slot.id.clone(), slot.name.clone(), merge_v5_args(&slot.pieces)))
                .collect();
            let text_parsed: Vec<(String, String, Value)> = round
                .text_calls
                .into_iter()
                .filter(|call| !call.name.is_empty())
                .map(|call| (String::new(), call.name, call.arguments))
                .collect();

            let is_real = |name: &str| {
                name == "DeferExecuteTool"
                    || (name != "ToolSearch"
                        && (self.declared.contains(name)
                            || self
                                .offered
                                .iter()
                                .any(|t| t.name.eq_ignore_ascii_case(name))
                            || resolve_declared(self.offered, name, false).is_some()))
            };
            let mut real: Vec<&(String, String, Value)> = native_parsed
                .iter()
                .filter(|(_, name, _)| is_real(name))
                .collect();
            if real.is_empty() {
                real.extend(text_parsed.iter().filter(|(_, name, _)| is_real(name)));
            }
            let native_searches: Vec<&(String, String, Value)> = native_parsed
                .iter()
                .filter(|(_, name, _)| name == "ToolSearch")
                .collect();
            let text_searches: Vec<&(String, String, Value)> = text_parsed
                .iter()
                .filter(|(_, name, _)| name == "ToolSearch")
                .collect();

            if round.finish == "tool_calls" && !native_searches.is_empty() && real.is_empty() {
                if self.context_id.is_empty() {
                    let err = Error::http(502, "Trae v5 工具发现阶段缺少会话上下文，无法继续");
                    return Err(self.fail_and_close(err));
                }
                let mut results = Vec::with_capacity(native_searches.len());
                for (cid, _, args) in native_searches {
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

            // 模型把 ToolSearch 以 DSML/XML 文本形式漏进正文流：服务端历史里没有对应
            // tool_call_id，必须用同一会话上下文的用户续问消息把工具定义直接喂回模型。
            if !text_searches.is_empty() && real.is_empty() {
                if self.text_search_retries >= MAX_TEXT_SEARCH_ROUNDS {
                    let err = Error::http(502, "Trae v5 文本工具发现轮次超出上限");
                    return Err(self.fail_and_close(err));
                }
                let mut requested_names = Vec::new();
                for (_, _, args) in text_searches {
                    for name in extract_search_names(args) {
                        if !requested_names.iter().any(|existing| existing == &name) {
                            requested_names.push(name);
                        }
                    }
                }
                let schemas = tool_search_text(&requested_names, self.offered);
                let follow_up = format!(
                    "[ToolSearch result]\n{schemas}\n\n\
The requested tool definitions are provided above. Now invoke the required tool directly with DeferExecuteTool({{\"toolName\":\"<ToolName>\",\"params\":{{<arguments of the tool>}}}}). Do not call ToolSearch again for these tools, and do not output raw DSML or XML markup as plain text."
                );
                reader = match self.open_user_text_continuation(opener, &follow_up) {
                    Ok(next) => next,
                    Err(err) => return Err(self.fail_and_close(err)),
                };
                self.text_search_retries += 1;
                continue;
            }

            if round.finish == "tool_calls" && !native_parsed.is_empty() && real.is_empty() {
                let err = Error::http(502, "Trae v5 调用了客户端未声明的工具，已中止本轮");
                return Err(self.fail_and_close(err));
            }

            if real.is_empty() && !text_parsed.is_empty() {
                let undeclared: Vec<String> = text_parsed
                    .iter()
                    .map(|(_, name, _)| name.clone())
                    .filter(|name| name != "ToolSearch" && !is_real(name))
                    .take(3)
                    .collect();
                if !undeclared.is_empty() {
                    if self.tool_reject_retries < MAX_TOOL_REJECT_RETRIES {
                        let reminder = format!(
                            "Your previous turn tried to invoke undeclared tool(s) {} via text markup. Only tools declared in this session are available, and every call must go through ToolSearch and DeferExecuteTool rather than raw DSML/XML text.",
                            undeclared.join(", ")
                        );
                        if let Some(next) = self.continue_with_user_text(opener, &reminder)? {
                            self.tool_reject_retries += 1;
                            reader = next;
                            continue;
                        }
                    }
                    let err = Error::http(502, "Trae v5 调用了客户端未声明的工具，已中止本轮");
                    return Err(self.fail_and_close(err));
                }
            }

            if real.is_empty() && round.truncated_text_call {
                let err = Error::http(502, "Trae v5 工具调用在完成前被截断，未提交不完整调用");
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
        let mut text_calls: Vec<TextToolCall> = Vec::new();
        let mut text_tools = if self.offered.is_empty() && self.declared.is_empty() {
            TextToolParser::disabled()
        } else {
            let mut allowed = Vec::with_capacity(self.declared.len() + self.offered.len() + 2);
            allowed.push("ToolSearch".to_string());
            allowed.push("DeferExecuteTool".to_string());
            for name in self.declared {
                allowed.push(name.clone());
            }
            for tool in self.offered {
                allowed.push(tool.name.clone());
            }
            TextToolParser::new(allowed)
        };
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
                        return Err(errors::upstream_on("v5", 200, &json!({ "message": data_trimmed })));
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
                        | "history"
                ) {
                    last_progress = now;
                } else if now.saturating_sub(last_progress) > STALL_TIMEOUT_MS {
                    return Err(errors::upstream(
                        400,
                        &json!({ "providerCode": "trae_v5_stall" }),
                    ));
                }

                match ev.as_str() {
                    "error" => return Err(errors::upstream_on("v5", 200, &parsed)),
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
                        if !src.is_empty()
                            && history_mentions_tool_rejected(parsed.pointer("/history/messages"))
                            && !rejected_tools.iter().any(|existing| existing == src)
                        {
                            rejected_tools.push(src.to_string());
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
                            let out = text_tools.push(delta)?;
                            if !out.text.is_empty() {
                                if !out.text.trim().is_empty() {
                                    runner.said_text = true;
                                }
                                runner.emit_frame(json!({ "content": out.text }), None, None)?;
                            }
                            if !out.calls.is_empty() {
                                text_calls.extend(out.calls);
                                runner.keepalive()?;
                            } else if out.holding_call {
                                runner.keepalive()?;
                            }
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

        let tail = text_tools.finish()?;
        if !tail.text.is_empty() {
            if !tail.text.trim().is_empty() {
                self.said_text = true;
            }
            self.emit_frame(json!({ "content": tail.text }), None, None)?;
        }
        text_calls.extend(tail.calls);
        let truncated_text_call = text_tools.had_truncated_call();

        Ok(RoundResult {
            finish,
            usage,
            tool_order,
            tool_slots,
            rejected_tools,
            text_calls,
            truncated_text_call,
        })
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
            after_compaction: false,
        }
    }

    #[test]
    fn continuation_payload_carries_after_compaction_when_enabled() {
        let mut ctx = dummy_ctx();
        ctx.after_compaction = true;
        let declared = HashSet::new();
        let runner = V5Runner::new(
            MockSink::default(),
            "deepseek-v4.1-flash-1214-max",
            "umid-1",
            &declared,
            &[],
            &ctx,
        )
        .unwrap();
        let payload = runner.build_continuation_payload(json!({ "tool_results": [] }));
        assert_eq!(payload["after_compaction"], json!(true));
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
                Some(SessionCacheUsage {
                    input_tokens: input,
                    output_tokens: output,
                    cache_read_tokens: 2816,
                    cache_write_tokens: None,
                    credits: Some(0.28),
                })
            })
            .unwrap();

        assert_eq!(opener.seen.len(), 1);
        assert_eq!(opener.seen[0]["context_id"], json!("ctx_1"));
        assert_eq!(opener.seen[0]["history_id_list"], json!(["h1"]));
        assert_eq!(backfill_ids, vec![("umid-1".to_string(), 6006, 12)]);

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
        assert_eq!(finish_frame["usage"]["credit"], json!(0.28));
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

    #[test]
    fn recovers_dsml_tool_search_then_dsml_defer_execute_without_leaking_tags() {
        let declared: HashSet<String> = ["pwsh", "mcp__mem0__mem0_search", "read", "write", "edit"]
            .into_iter()
            .map(str::to_string)
            .collect();
        let offered = vec![
            OfferedTool {
                name: "pwsh".into(),
                description: "Run PowerShell command".into(),
                parameters: json!({ "type": "object", "properties": { "command": { "type": "string" } } }),
            },
            OfferedTool {
                name: "read".into(),
                description: "Read file".into(),
                parameters: json!({ "type": "object", "properties": { "path": { "type": "string" } } }),
            },
        ];
        let ctx = dummy_ctx();
        let mut runner = V5Runner::new(
            MockSink::default(),
            "deepseek-v4.1-flash-1214",
            "umid-dsml-1",
            &declared,
            &offered,
            &ctx,
        )
        .unwrap();

        let dsml_search = r#"< | | DSML | | calls> < | | DSML | | invoke name="ToolSearch"> < | | DSML | | parameter name="tool_names" string="false">["pwsh", "mcp__mem0__mem0_search", "read", "write", "edit"]</ | | DSML | | parameter> </ | | DSML | | invoke> </ | | DSML | | calls>"#;
        let mut round1 = String::from(
            "event: context_config\ndata: {\"context_id\":\"ctx_dsml\"}\n\n\
             event: history\ndata: {\"history\":{\"history_id\":\"h_dsml_1\"}}\n\n\
             event: reasoning_delta\ndata: {\"delta\":\"先查工具\"}\n\n",
        );
        for chunk in dsml_search.as_bytes().chunks(11) {
            let piece = std::str::from_utf8(chunk).unwrap();
            round1.push_str(&format!(
                "event: output_text_delta\ndata: {}\n\n",
                json!({ "delta": piece })
            ));
        }
        round1.push_str(
            "event: token_usage\ndata: {\"prompt_tokens\":64600,\"completion_tokens\":30}\n\n\
             event: request_completion\ndata: {\"status\":\"completed\",\"finish_reason\":\"stop\"}\n\n",
        );

        let dsml_defer = concat!(
            "<｜｜DSML｜｜ calls>",
            "<｜｜DSML｜｜ invoke name=\"DeferExecuteTool\">",
            "<｜｜DSML｜｜ parameter name=\"toolName\" string=\"true\">pwsh</｜｜DSML｜｜ parameter>",
            "<｜｜DSML｜｜ parameter name=\"params\" string=\"false\">{\"command\":\"git status\"}</｜｜DSML｜｜ parameter>",
            "</｜｜DSML｜｜ invoke>",
            "</｜｜DSML｜｜ calls>"
        );
        let mut round2 = String::new();
        let chars: Vec<char> = dsml_defer.chars().collect();
        for chunk in chars.chunks(7) {
            let piece: String = chunk.iter().collect();
            round2.push_str(&format!(
                "event: output_text_delta\ndata: {}\n\n",
                json!({ "delta": piece })
            ));
        }
        round2.push_str(
            "event: token_usage\ndata: {\"prompt_tokens\":65000,\"completion_tokens\":25}\n\n\
             event: request_completion\ndata: {\"status\":\"completed\",\"finish_reason\":\"stop\"}\n\n",
        );

        let mut opener = MockOpener {
            replies: VecDeque::from([MemReader::from_str(&round2)]),
            seen: Vec::new(),
        };
        runner
            .run(MemReader::from_str(&round1), &mut opener, |_, _, _| None)
            .unwrap();

        assert_eq!(opener.seen.len(), 1);
        assert_eq!(opener.seen[0]["context_id"], json!("ctx_dsml"));
        assert_eq!(opener.seen[0]["history_id_list"], json!(["h_dsml_1"]));
        let follow_up = opener.seen[0]["input"]["user_message"]["messages"][0]["text_content"]
            .as_str()
            .unwrap();
        assert!(follow_up.contains("[ToolSearch result]"));
        assert!(follow_up.contains("## pwsh"));
        assert!(follow_up.contains("## read"));

        let sink = runner.into_sink();
        let emitted_text: String = sink
            .events
            .iter()
            .filter_map(|e| e["choices"][0]["delta"]["content"].as_str())
            .collect();
        assert_eq!(emitted_text, "", "不应向客户端泄漏任何 DSML 原文");

        let tc = sink
            .events
            .iter()
            .find_map(|e| e["choices"][0]["delta"]["tool_calls"].as_array())
            .expect("应产出标准 tool_calls");
        assert_eq!(tc.len(), 1);
        assert_eq!(tc[0]["function"]["name"], json!("pwsh"));
        assert_eq!(
            serde_json::from_str::<Value>(tc[0]["function"]["arguments"].as_str().unwrap()).unwrap(),
            json!({ "command": "git status" })
        );
        assert_eq!(
            sink.events.last().unwrap()["choices"][0]["finish_reason"],
            json!("tool_calls")
        );
    }

    #[test]
    fn recovers_direct_dsml_client_call_and_strips_stray_closers_beside_native_call() {
        let declared: HashSet<String> = ["read".to_string()].into_iter().collect();
        let offered = vec![OfferedTool {
            name: "read".into(),
            description: "Read file".into(),
            parameters: json!({ "type": "object", "properties": { "path": { "type": "string" } } }),
        }];
        let ctx = dummy_ctx();

        let mut runner = V5Runner::new(
            MockSink::default(),
            "deepseek-v4.1-flash-1214",
            "umid-dsml-2",
            &declared,
            &offered,
            &ctx,
        )
        .unwrap();
        let direct = format!(
            "event: output_text_delta\ndata: {}\n\n\
             event: request_completion\ndata: {{\"status\":\"completed\",\"finish_reason\":\"stop\"}}\n\n",
            json!({
                "delta": "先读文件。\n<｜｜DSML｜｜ calls><｜｜DSML｜｜ invoke name=\"read\"><｜｜DSML｜｜ parameter name=\"path\" string=\"true\">src/lib.rs</｜｜DSML｜｜ parameter></｜｜DSML｜｜ invoke></｜｜DSML｜｜ calls>"
            })
        );
        let mut opener = MockOpener { replies: VecDeque::new(), seen: Vec::new() };
        runner
            .run(MemReader::from_str(&direct), &mut opener, |_, _, _| None)
            .unwrap();
        assert!(opener.seen.is_empty());
        let sink = runner.into_sink();
        let emitted_text: String = sink
            .events
            .iter()
            .filter_map(|e| e["choices"][0]["delta"]["content"].as_str())
            .collect();
        assert_eq!(emitted_text, "先读文件。\n");
        let tc = sink
            .events
            .iter()
            .find_map(|e| e["choices"][0]["delta"]["tool_calls"].as_array())
            .unwrap();
        assert_eq!(tc[0]["function"]["name"], json!("read"));
        assert_eq!(
            serde_json::from_str::<Value>(tc[0]["function"]["arguments"].as_str().unwrap()).unwrap(),
            json!({ "path": "src/lib.rs" })
        );

        let mut runner2 = V5Runner::new(
            MockSink::default(),
            "deepseek-v4.1-flash-1214",
            "umid-dsml-3",
            &declared,
            &offered,
            &ctx,
        )
        .unwrap();
        let stray = concat!(
            "event: tool_call_delta\ndata: {\"tool_call_id\":\"tc1\",\"tool_name\":\"DeferExecuteTool\",\"arguments_delta\":\"{\\\"toolName\\\":\\\"read\\\",\\\"params\\\":{\\\"path\\\":\\\"a.rs\\\"}}\"}\n\n",
            "event: output_text_delta\ndata: {\"delta\":\"</｜｜DSML｜｜ calls>\"}\n\n",
            "event: request_completion\ndata: {\"status\":\"completed\",\"finish_reason\":\"tool_calls\"}\n\n",
        );
        let mut opener2 = MockOpener { replies: VecDeque::new(), seen: Vec::new() };
        runner2
            .run(MemReader::from_str(stray), &mut opener2, |_, _, _| None)
            .unwrap();
        let sink2 = runner2.into_sink();
        let leaked: String = sink2
            .events
            .iter()
            .filter_map(|e| e["choices"][0]["delta"]["content"].as_str())
            .collect();
        assert_eq!(leaked, "");
        assert_eq!(
            sink2.events[0]["choices"][0]["delta"]["tool_calls"][0]["function"]["name"],
            json!("read")
        );
    }

    #[test]
    fn recovers_flat_underscore_tool_search_then_defer_execute_without_leaking_tags() {
        let declared: HashSet<String> = ["exec_command".to_string()].into_iter().collect();
        let offered = vec![OfferedTool {
            name: "exec_command".into(),
            description: "Run command".into(),
            parameters: json!({ "type": "object", "properties": { "cmd": { "type": "string" } } }),
        }];
        let ctx = dummy_ctx();
        let mut runner = V5Runner::new(
            MockSink::default(),
            "deepseek-v4.1-flash-1214",
            "umid-flat-1",
            &declared,
            &offered,
            &ctx,
        )
        .unwrap();

        let flat_search = "<tool_search>\n{\"tool_names\":[\"exec_command\"]}\n</tool_search>";
        let mut round1 = String::from(
            "event: context_config\ndata: {\"context_id\":\"ctx_flat\"}\n\n\
             event: history\ndata: {\"history\":{\"history_id\":\"h_flat_1\"}}\n\n",
        );
        for chunk in flat_search.as_bytes().chunks(5) {
            let piece = std::str::from_utf8(chunk).unwrap();
            round1.push_str(&format!(
                "event: output_text_delta\ndata: {}\n\n",
                json!({ "delta": piece })
            ));
        }
        round1.push_str(
            "event: token_usage\ndata: {\"prompt_tokens\":1000,\"completion_tokens\":20}\n\n\
             event: request_completion\ndata: {\"status\":\"completed\",\"finish_reason\":\"stop\"}\n\n",
        );

        let flat_defer = "<defer_execute_tool>{\"toolName\":\"exec_command\",\"params\":{\"cmd\":\"git status\"}}</defer_execute_tool>";
        let mut round2 = String::new();
        for chunk in flat_defer.as_bytes().chunks(6) {
            let piece = std::str::from_utf8(chunk).unwrap();
            round2.push_str(&format!(
                "event: output_text_delta\ndata: {}\n\n",
                json!({ "delta": piece })
            ));
        }
        round2.push_str(
            "event: token_usage\ndata: {\"prompt_tokens\":1100,\"completion_tokens\":15}\n\n\
             event: request_completion\ndata: {\"status\":\"completed\",\"finish_reason\":\"stop\"}\n\n",
        );

        let mut opener = MockOpener {
            replies: VecDeque::from([MemReader::from_str(&round2)]),
            seen: Vec::new(),
        };
        runner.run(MemReader::from_str(&round1), &mut opener, |_, _, _| None).unwrap();

        assert_eq!(opener.seen.len(), 1);
        let follow_up = opener.seen[0]["input"]["user_message"]["messages"][0]["text_content"]
            .as_str()
            .unwrap();
        assert!(follow_up.contains("[ToolSearch result]"));
        assert!(follow_up.contains("## exec_command"));

        let sink = runner.into_sink();
        let emitted_text: String = sink
            .events
            .iter()
            .filter_map(|e| e["choices"][0]["delta"]["content"].as_str())
            .collect();
        assert_eq!(emitted_text, "", "不应向客户端泄漏任何文本标签");

        let tc = sink
            .events
            .iter()
            .find_map(|e| e["choices"][0]["delta"]["tool_calls"].as_array())
            .expect("应产出标准 tool_calls");
        assert_eq!(tc.len(), 1);
        assert_eq!(tc[0]["function"]["name"], json!("exec_command"));
        assert_eq!(
            serde_json::from_str::<Value>(tc[0]["function"]["arguments"].as_str().unwrap()).unwrap(),
            json!({ "cmd": "git status" })
        );
        assert_eq!(
            sink.events.last().unwrap()["choices"][0]["finish_reason"],
            json!("tool_calls")
        );
    }

    #[test]
    fn slow_history_frame_refreshes_stall_clock_while_progress_notice_still_stalls() {
        struct ClockSink {
            times: VecDeque<i64>,
            last: i64,
            events: Vec<Value>,
            seq: u64,
        }
        impl ClockSink {
            fn new(times: Vec<i64>) -> Self {
                let first = *times.first().unwrap_or(&0);
                Self { times: VecDeque::from(times), last: first, events: Vec::new(), seq: 0 }
            }
        }
        impl StreamSink for ClockSink {
            fn head(&mut self, _status: u16) -> Result<()> { Ok(()) }
            fn event(&mut self, value: &Value) -> Result<()> { self.events.push(value.clone()); Ok(()) }
            fn bytes(&mut self, _data: &[u8]) -> Result<()> { Ok(()) }
            fn now_ms(&mut self) -> Result<i64> {
                if let Some(t) = self.times.pop_front() {
                    self.last = t;
                }
                Ok(self.last)
            }
            fn random_hex(&mut self, count: usize) -> Result<String> {
                self.seq += 1;
                let s = format!("{:0width$x}", self.seq, width = count * 2);
                Ok(s[s.len() - count * 2..].to_string())
            }
        }

        let declared = HashSet::new();
        let ctx = dummy_ctx();
        let t0 = 1_766_724_000_000_i64;
        // 1. 超大 history 帧耗时 95 秒到达不应误杀，随后的 output 正常完成。
        let ok_sink = ClockSink::new(vec![t0, t0, t0 + 95_000, t0 + 96_000, t0 + 96_500]);
        let mut runner = V5Runner::new(ok_sink, "deepseek-v4.1-flash-1214-max", "u1", &declared, &[], &ctx).unwrap();
        let body_ok = concat!(
            "event: history\ndata: {\"history\":{\"history_id\":\"h1\",\"messages\":[{\"role\":\"user\",\"content\":\"long\"}]}}\n\n",
            "event: output_text_delta\ndata: {\"delta\":\"ok\"}\n\n",
            "event: request_completion\ndata: {\"status\":\"completed\",\"finish_reason\":\"stop\"}\n\n",
        );
        let mut opener = MockOpener { replies: VecDeque::new(), seen: Vec::new() };
        runner.run(MemReader::from_str(body_ok), &mut opener, |_, _, _| None).unwrap();

        // 2. history 到达并刷新时钟后，再持续 95 秒只发 progress_notice 仍应正常判 trae_v5_stall。
        let stall_sink = ClockSink::new(vec![t0, t0, t0 + 95_000, t0 + 190_000]);
        let mut runner2 = V5Runner::new(stall_sink, "deepseek-v4.1-flash-1214-max", "u2", &declared, &[], &ctx).unwrap();
        let body_stall = concat!(
            "event: history\ndata: {\"history\":{\"history_id\":\"h1\"}}\n\n",
            "event: progress_notice\ndata: {\"notice\":\"waiting\"}\n\n",
        );
        let err = runner2
            .run(MemReader::from_str(body_stall), &mut opener, |_, _, _| None)
            .expect_err("history 后持续 95s 仅 progress_notice 应触发 stall");
        assert_eq!(err.code.as_deref(), Some("trae_v5_stall"));
    }
}
