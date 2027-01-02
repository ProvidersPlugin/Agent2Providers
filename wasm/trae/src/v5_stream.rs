//! Trae CN Agent v5（`POST /api/agent/v5/generate`）流式 SSE 桥接与多轮延续循环。
//!
//! 关键能力：
//! - 实时透传 `reasoning_delta` / `output_text_delta`（首帧发出后绝不重放）；
//! - 自动完成 `ToolSearch` 工具发现轮次、`DeferExecuteTool` 解包（严格白名单校验）与裸名工具拒绝提醒续问；
//! - 静默过滤占位槽（裸原生 / `DeferExecuteTool` 内层 / 文本解析），纯占位槽回合修正 `finish_reason` 为 `"stop"`，
//!   同轮含 `ToolSearch` 时补全错误回执防上游 `5300001`；
//! - 纯推理无正文且无工具调用时同上下文续问（最多 3 次）；
//! - 仅收到 `progress_notice` 且 90 秒无有效进展时主动报 `400 trae_v5_stall`；
//! - `request_completion` 返回 `compaction_required` 时转为 `413 trae_compaction_required`；
//! - 流结束前按本轮 `user_message_id` 回填真实提示词缓存命中数，并输出跨轮会话快照。

use std::collections::{HashMap, HashSet};

use agent2api_wasm_sdk::{
    http, json,
    text_tools::{TextToolCall, TextToolParser},
    Error, Result, Value,
};

use super::{
    agent_v3_crypto,
    agent_v3_stream::StreamSink,
    agent_v3_tools::{declared_call, OfferedTool},
    client, endpoints, errors,
    stream::{apply_session_cache_backfill, zero_cache_read_tokens, SessionCacheUsage},
    util,
    v5::{self, build_continuation_payload, V5ContinuationContext},
    v5_session::PendingCall,
    v5_tools::{
        extract_search_names, is_defer_execute_name, is_tool_search_name, is_tool_slot_name,
        map_v5_finish, merge_v5_args, resolve_declared, strip_slot_prefixes, tool_search_text,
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

#[derive(Clone, Debug, Default)]
pub struct V5SessionSnapshot {
    pub context_id: String,
    pub history_ids: Vec<String>,
    pub pending_calls: Vec<PendingCall>,
    pub can_continue_user: bool,
    pub clean_for_session: bool,
}

struct ToolDeltaSlot {
    id: String,
    name: String,
    pieces: Vec<String>,
    placeholder: bool,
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

struct ResolvedCall {
    id: String,
    name: String,
    args: Value,
    from_native_defer: bool,
    upstream_id: String,
}

enum DeferUnwrap {
    Valid { name: String, args: Value },
    Placeholder,
    Invalid(String),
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
    saw_placeholder_pollution: bool,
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
    session_snapshot: V5SessionSnapshot,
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
            saw_placeholder_pollution: false,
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
            session_snapshot: V5SessionSnapshot::default(),
        })
    }

    pub fn with_session_state(mut self, context_id: String, history_ids: Vec<String>) -> Self {
        self.context_id = context_id;
        self.history_ids = history_ids;
        self
    }

    pub fn session_snapshot(&self) -> &V5SessionSnapshot {
        &self.session_snapshot
    }

    #[cfg(test)]
    pub fn into_sink(self) -> S {
        self.sink
    }

    fn is_client_declared(&self, name: &str) -> bool {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            return false;
        }
        self.declared.contains(trimmed)
            || self
                .declared
                .iter()
                .any(|d| d.eq_ignore_ascii_case(trimmed))
            || self
                .offered
                .iter()
                .any(|t| t.name.eq_ignore_ascii_case(trimmed))
    }

    fn is_placeholder_slot(&self, name: &str) -> bool {
        is_tool_slot_name(name)
            && !self.is_client_declared(name)
            && !self.is_client_declared(strip_slot_prefixes(name))
    }

    fn resolve_client_name(&self, raw: &str) -> Option<String> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return None;
        }
        if let Some(tool) = resolve_declared(self.offered, trimmed, false) {
            return Some(tool.name.clone());
        }
        if self.declared.contains(trimmed) {
            return Some(trimmed.to_string());
        }
        self.declared
            .iter()
            .find(|d| d.eq_ignore_ascii_case(trimmed))
            .cloned()
    }

    fn finalize_client_call(&self, raw_name: &str, params: Value) -> Option<(String, Value)> {
        let trimmed = raw_name.trim();
        if trimmed.is_empty()
            || is_tool_search_name(trimmed)
            || is_defer_execute_name(trimmed)
            || self.is_placeholder_slot(trimmed)
        {
            return None;
        }
        if let Some(resolved) = self.resolve_client_name(trimmed) {
            if is_tool_search_name(&resolved)
                || is_defer_execute_name(&resolved)
                || self.is_placeholder_slot(&resolved)
            {
                return None;
            }
            let (final_name, final_args) =
                declared_call(resolved, params, self.declared, self.offered);
            if !final_name.is_empty()
                && !is_tool_search_name(&final_name)
                && !is_defer_execute_name(&final_name)
                && !self.is_placeholder_slot(&final_name)
                && self.resolve_client_name(&final_name).is_some()
            {
                return Some((final_name, final_args));
            }
            return None;
        }
        let (mapped_name, mapped_args) =
            declared_call(trimmed.to_string(), params, self.declared, self.offered);
        if mapped_name.is_empty()
            || is_tool_search_name(&mapped_name)
            || is_defer_execute_name(&mapped_name)
            || self.is_placeholder_slot(&mapped_name)
        {
            return None;
        }
        self.resolve_client_name(&mapped_name)
            .map(|canonical| (canonical, mapped_args))
    }

    fn unwrap_defer_execute(&self, args: &Value) -> DeferUnwrap {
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
        if tn.is_empty() {
            return DeferUnwrap::Invalid(String::new());
        }
        if self.is_placeholder_slot(tn) {
            return DeferUnwrap::Placeholder;
        }
        if is_tool_search_name(tn) || is_defer_execute_name(tn) {
            return DeferUnwrap::Invalid(tn.to_string());
        }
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
        match self.finalize_client_call(tn, params) {
            Some((name, args)) => DeferUnwrap::Valid { name, args },
            None => DeferUnwrap::Invalid(tn.to_string()),
        }
    }

    fn reset_round_reasoning(&mut self) {
        self.reasoning_buf.clear();
        self.reasoning_chars = 0;
        self.last_reasoning.clear();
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
        let duplicate = (incoming == self.last_reasoning && has_at_least_chars(incoming, 64))
            || (self.reasoning_chars >= 64
                && has_at_least_chars(incoming, 64)
                && self.reasoning_buf.ends_with(incoming));
        self.last_reasoning.clear();
        self.last_reasoning.push_str(incoming);
        if duplicate {
            return Ok(String::new());
        }
        let delta = if self.reasoning_chars >= 32 {
            incoming
                .strip_prefix(self.reasoning_buf.as_str())
                .unwrap_or(incoming)
        } else {
            incoming
        };
        if self.reasoning_buf.len().saturating_add(delta.len()) > MAX_REASONING_BUFFER {
            return Err(Error::http(502, "Trae v5 思考流超过受控缓冲大小"));
        }
        if self.reasoning_chars < 64 {
            self.reasoning_chars += delta.chars().take(64 - self.reasoning_chars).count();
        }
        self.reasoning_buf.push_str(delta);
        Ok(delta.to_string())
    }

    fn build_continuation_payload(&self, input: Value) -> Value {
        build_continuation_payload(&self.context_id, &self.history_ids, self.continuation, input)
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
            self.reset_round_reasoning();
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

            let mut native_real: Vec<ResolvedCall> = Vec::new();
            let mut native_searches: Vec<(String, Value)> = Vec::new();
            let mut undeclared_native: Vec<String> = Vec::new();
            let mut dropped_native_placeholders: Vec<(String, String)> = Vec::new();
            let mut dropped_placeholder = false;

            for key in &round.tool_order {
                let Some(slot) = round.tool_slots.get(key) else {
                    continue;
                };
                if slot.name.is_empty() {
                    continue;
                }
                if slot.placeholder || self.is_placeholder_slot(&slot.name) {
                    dropped_placeholder = true;
                    dropped_native_placeholders.push((slot.id.clone(), slot.name.clone()));
                    continue;
                }
                let merged = merge_v5_args(&slot.pieces);
                if is_tool_search_name(&slot.name) {
                    native_searches.push((slot.id.clone(), merged));
                } else if is_defer_execute_name(&slot.name) {
                    match self.unwrap_defer_execute(&merged) {
                        DeferUnwrap::Valid { name, args } => {
                            native_real.push(ResolvedCall {
                                id: slot.id.clone(),
                                name,
                                args,
                                from_native_defer: true,
                                upstream_id: slot.id.clone(),
                            });
                        }
                        DeferUnwrap::Placeholder => {
                            dropped_placeholder = true;
                            dropped_native_placeholders.push((slot.id.clone(), slot.name.clone()));
                        }
                        DeferUnwrap::Invalid(bad) => {
                            undeclared_native.push(if bad.is_empty() {
                                slot.name.clone()
                            } else {
                                bad
                            });
                        }
                    }
                } else {
                    let params = if merged.is_object() {
                        merged
                    } else {
                        json!({})
                    };
                    if let Some((name, args)) = self.finalize_client_call(&slot.name, params) {
                        native_real.push(ResolvedCall {
                            id: slot.id.clone(),
                            name,
                            args,
                            from_native_defer: false,
                            upstream_id: slot.id.clone(),
                        });
                    } else {
                        undeclared_native.push(slot.name.clone());
                    }
                }
            }

            let mut text_real: Vec<ResolvedCall> = Vec::new();
            let mut text_searches: Vec<Value> = Vec::new();
            let mut undeclared_text: Vec<String> = Vec::new();

            for call in round.text_calls {
                if call.name.is_empty() {
                    continue;
                }
                if self.is_placeholder_slot(&call.name) {
                    dropped_placeholder = true;
                    continue;
                }
                if is_tool_search_name(&call.name) {
                    text_searches.push(call.arguments);
                } else if is_defer_execute_name(&call.name) {
                    match self.unwrap_defer_execute(&call.arguments) {
                        DeferUnwrap::Valid { name, args } => {
                            text_real.push(ResolvedCall {
                                id: String::new(),
                                name,
                                args,
                                from_native_defer: false,
                                upstream_id: String::new(),
                            });
                        }
                        DeferUnwrap::Placeholder => {
                            dropped_placeholder = true;
                        }
                        DeferUnwrap::Invalid(bad) => {
                            undeclared_text.push(if bad.is_empty() { call.name } else { bad });
                        }
                    }
                } else {
                    let params = if call.arguments.is_object() {
                        call.arguments
                    } else {
                        json!({})
                    };
                    if let Some((name, args)) = self.finalize_client_call(&call.name, params) {
                        text_real.push(ResolvedCall {
                            id: String::new(),
                            name,
                            args,
                            from_native_defer: false,
                            upstream_id: String::new(),
                        });
                    } else {
                        undeclared_text.push(call.name);
                    }
                }
            }

            if dropped_placeholder {
                self.saw_placeholder_pollution = true;
            }

            let real = if !native_real.is_empty() {
                native_real
            } else {
                text_real
            };

            if round.finish == "tool_calls" && !native_searches.is_empty() && real.is_empty() {
                if self.context_id.is_empty() {
                    let err = Error::http(502, "Trae v5 工具发现阶段缺少会话上下文，无法继续");
                    return Err(self.fail_and_close(err));
                }
                let mut results =
                    Vec::with_capacity(native_searches.len() + dropped_native_placeholders.len());
                for (cid, args) in native_searches {
                    let names = extract_search_names(&args);
                    let call_id = if cid.is_empty() {
                        format!("call_{}", self.sink.random_hex(8)?)
                    } else {
                        cid
                    };
                    results.push(json!({
                        "tool_call_id": call_id,
                        "tool_name": "ToolSearch",
                        "status": "success",
                        "content": tool_search_text(&names, self.offered),
                        "is_truncated": false,
                    }));
                }
                // 防上游 5300001：若同轮存在被丢弃的原生占位槽调用，必须补全 error 回执覆盖全部 source calls。
                for (cid, orig_name) in dropped_native_placeholders {
                    let call_id = if cid.is_empty() {
                        format!("call_{}", self.sink.random_hex(8)?)
                    } else {
                        cid
                    };
                    results.push(json!({
                        "tool_call_id": call_id,
                        "tool_name": orig_name,
                        "status": "error",
                        "content": "This placeholder slot is not callable.",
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
                for args in text_searches {
                    for name in extract_search_names(&args) {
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

            if !undeclared_native.is_empty() && real.is_empty() {
                let err = Error::http(502, "Trae v5 调用了客户端未声明的工具，已中止本轮");
                return Err(self.fail_and_close(err));
            }

            if real.is_empty() && !undeclared_text.is_empty() {
                let undeclared: Vec<String> = undeclared_text.into_iter().take(3).collect();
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

            if real.is_empty() && round.truncated_text_call {
                let err = Error::http(502, "Trae v5 工具调用在完成前被截断，未提交不完整调用");
                return Err(self.fail_and_close(err));
            }

            let pure_placeholder_turn = dropped_placeholder && round.rejected_tools.is_empty();
            if real.is_empty()
                && !pure_placeholder_turn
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

            let all_native_defer = !real.is_empty()
                && real
                    .iter()
                    .all(|call| call.from_native_defer && !call.upstream_id.is_empty());
            let mut out_calls = Vec::with_capacity(real.len());
            let mut pending_calls = Vec::new();
            for call in real {
                let call_id = if call.id.is_empty() {
                    format!("call_{}", self.sink.random_hex(8)?)
                } else {
                    call.id
                };
                if all_native_defer {
                    pending_calls.push(PendingCall {
                        client_id: call_id.clone(),
                        upstream_id: call.upstream_id,
                    });
                }
                out_calls.push((call_id, call.name, call.args.to_string()));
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
            } else if out_calls.is_empty() && round.finish == "tool_calls" {
                "stop"
            } else {
                round.finish
            };
            self.emit_frame(json!({}), Some(final_reason), final_usage)?;
            self.sink.bytes(b"data: [DONE]\n\n")?;

            let can_cache_base = !self.saw_placeholder_pollution
                && !self.context_id.is_empty()
                && !self.history_ids.is_empty();
            let (clean_for_session, saved_pending, can_continue_user) = if !can_cache_base {
                (false, Vec::new(), false)
            } else if final_reason == "tool_calls" && !pending_calls.is_empty() {
                (true, pending_calls, false)
            } else if final_reason == "stop" && out_calls.is_empty() {
                (true, Vec::new(), true)
            } else {
                (false, Vec::new(), false)
            };
            self.session_snapshot = V5SessionSnapshot {
                context_id: self.context_id.clone(),
                history_ids: self.history_ids.clone(),
                pending_calls: saved_pending,
                can_continue_user,
                clean_for_session,
            };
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
                        return Err(errors::upstream_on(
                            "v5",
                            200,
                            &json!({ "message": data_trimmed }),
                        ));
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
                            && !runner.is_placeholder_slot(src)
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
                                runner.emit_frame(
                                    json!({ "reasoning_content": piece }),
                                    None,
                                    None,
                                )?;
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
                            let is_ph = !name.is_empty() && runner.is_placeholder_slot(&name);
                            tool_order.push(key.clone());
                            tool_slots.insert(
                                key.clone(),
                                ToolDeltaSlot {
                                    id: id.clone(),
                                    name: name.clone(),
                                    pieces: Vec::new(),
                                    placeholder: is_ph,
                                },
                            );
                        }
                        let slot = tool_slots.get_mut(&key).unwrap();
                        if !name.is_empty() {
                            slot.name = name;
                            if runner.is_placeholder_slot(&slot.name) {
                                slot.placeholder = true;
                                slot.pieces.clear();
                            }
                        }
                        if !id.is_empty() && slot.id.is_empty() {
                            slot.id = id;
                        }
                        if slot.placeholder {
                            runner.keepalive()?;
                            continue;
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
                        if !status.eq_ignore_ascii_case("compaction_required") {
                            let raw_finish = util::text(&parsed, &["finish_reason", "stop_reason"]);
                            if !raw_finish.is_empty() {
                                finish = Some(map_v5_finish(&raw_finish));
                            } else if status.eq_ignore_ascii_case("completed") {
                                finish = Some("stop");
                            }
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
            if status.eq_ignore_ascii_case("compaction_required") {
                return Err(errors::compaction_required());
            }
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
#[path = "v5_stream_tests.rs"]
mod tests;
