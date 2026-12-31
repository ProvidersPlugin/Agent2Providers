//! 流式 OpenAI Chat SSE 分片内容过滤器。
//!
//! 统一串联思考标签拆解（[`crate::thinking`]）与文本工具调用解析（[`crate::text_tools`]）：
//! 1. 保留 `id`、`object`、`created`、`model`、`usage`、`role` 与上游既有推理字段；
//! 2. 上游发出原生 `delta.tool_calls` 后安全冲刷残留文本并禁用 DSML 解析，防止重复或污染；
//! 3. 空闲状态下纯换行（`\r`/`\n`）分片原样透传，保留宿主 `sse_strip_newline_chunks` 开关语义；
//! 4. 其余 `delta.content` 先经思考拆解输出到 `delta.reasoning_content`，再将正文送入 DSML 状态机；
//! 5. DSML 结束时恢复声明工具名大小写、分配 `call_<hex>` 标识与连续 `index`，并将 `finish_reason: "stop"` 改写为 `"tool_calls"`；
//! 6. 结束时若存在未闭合/被截断的工具调用块，返回 HTTP 502 错误。

use base64::{engine::general_purpose::STANDARD, Engine};

use crate::{json, text_tools::{TextToolCall, TextToolParser}, thinking, Error, Result, Value};

const KEEPALIVE_INTERVAL_MS: i64 = 5_000;

#[derive(Debug, Default, PartialEq)]
pub struct FilterOutput {
    pub chunks: Vec<Value>,
    /// 处于较长 DSML 缓冲期间且距上次输出达到阈值时为 true，调用方在已发头后可输出 `: keepalive\n\n`。
    pub send_keepalive: bool,
}

pub struct ChatContentFilter {
    provider_label: String,
    declared_tools: Vec<String>,
    thinking: thinking::Parser,
    text_tools: TextToolParser,
    saw_native_tool_calls: bool,
    emitted_dsml_tools: bool,
    next_tool_index: usize,
    next_fallback_id: u64,
    last_emit_ms: Option<i64>,
    last_envelope: Option<Value>,
    finished: bool,
}

impl ChatContentFilter {
    pub fn new(declared_tools: Vec<String>) -> Self {
        Self::with_label(declared_tools, "")
    }

    pub fn with_label(declared_tools: Vec<String>, provider_label: impl Into<String>) -> Self {
        let declared_tools: Vec<String> = declared_tools
            .into_iter()
            .map(|name| name.trim().to_string())
            .filter(|name| !name.is_empty())
            .collect();
        let text_tools = if declared_tools.is_empty() {
            TextToolParser::disabled()
        } else {
            TextToolParser::new(declared_tools.iter().cloned())
        };
        Self {
            provider_label: provider_label.into(),
            declared_tools,
            thinking: thinking::Parser::default(),
            text_tools,
            saw_native_tool_calls: false,
            emitted_dsml_tools: false,
            next_tool_index: 0,
            next_fallback_id: 0,
            last_emit_ms: None,
            last_envelope: None,
            finished: false,
        }
    }

    fn truncated_error(&self) -> Error {
        let label = self.provider_label.trim();
        let message = if label.is_empty() {
            "工具调用响应被截断".to_string()
        } else {
            format!("{label} 工具调用响应被截断")
        };
        Error::http(502, message)
    }

    fn record_emit(&mut self) {
        let now = crate::now();
        if now > 0 {
            self.last_emit_ms = Some(now);
        }
    }

    fn check_keepalive(&mut self, holding: bool) -> bool {
        if !holding {
            return false;
        }
        let now = crate::now();
        if now <= 0 {
            return false;
        }
        match self.last_emit_ms {
            None => {
                self.last_emit_ms = Some(now);
                false
            }
            Some(last) if now.saturating_sub(last) >= KEEPALIVE_INTERVAL_MS => {
                self.last_emit_ms = Some(now);
                true
            }
            Some(_) => false,
        }
    }

    fn remember_envelope(&mut self, chunk: &Value) {
        let Some(src) = chunk.as_object() else {
            return;
        };
        let mut env = serde_json::Map::new();
        for key in [
            "id",
            "object",
            "created",
            "model",
            "system_fingerprint",
            "service_tier",
        ] {
            if let Some(val) = src.get(key) {
                env.insert(key.to_string(), val.clone());
            }
        }
        if !env.is_empty() {
            self.last_envelope = Some(Value::Object(env));
        }
    }

    fn sibling_chunk(&self, template: Option<&Value>, delta: Value, finish_reason: Value) -> Value {
        let mut frame = json!({
            "choices": [{
                "index": 0,
                "delta": delta,
                "finish_reason": finish_reason,
            }]
        });
        let source = template.or(self.last_envelope.as_ref());
        if let (Some(src), Some(dst)) = (source.and_then(Value::as_object), frame.as_object_mut()) {
            for key in [
                "id",
                "object",
                "created",
                "model",
                "system_fingerprint",
                "service_tier",
            ] {
                if let Some(val) = src.get(key) {
                    dst.insert(key.to_string(), val.clone());
                }
            }
        }
        frame
    }

    fn next_call_id(&mut self) -> String {
        if let Ok(encoded) = crate::host("random.bytes", json!({ "length": 12 })) {
            if let Some(text) = encoded.as_str() {
                if let Ok(bytes) = STANDARD.decode(text) {
                    if bytes.len() == 12 {
                        let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
                        return format!("call_{hex}");
                    }
                }
            }
        }
        self.next_fallback_id = self.next_fallback_id.saturating_add(1);
        let now_ms = crate::now().max(0) as u64;
        format!("call_{now_ms:012x}{:012x}", self.next_fallback_id)
    }

    fn resolve_tool_name(&self, name: &str) -> Option<String> {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            return None;
        }
        self.declared_tools
            .iter()
            .find(|declared| declared.eq_ignore_ascii_case(trimmed))
            .cloned()
    }

    fn build_tool_calls_value(&mut self, calls: Vec<TextToolCall>) -> Option<Value> {
        let mut out = Vec::new();
        for call in calls {
            let Some(name) = self.resolve_tool_name(&call.name) else {
                continue;
            };
            let arguments = if call.arguments.is_null() {
                "{}".to_string()
            } else {
                call.arguments.to_string()
            };
            let index = self.next_tool_index;
            self.next_tool_index = self.next_tool_index.saturating_add(1);
            let id = self.next_call_id();
            out.push(json!({
                "index": index,
                "id": id,
                "type": "function",
                "function": {
                    "name": name,
                    "arguments": arguments,
                }
            }));
        }
        if out.is_empty() {
            return None;
        }
        self.emitted_dsml_tools = true;
        Some(Value::Array(out))
    }

    fn split_thinking(&mut self, text: &str) -> (String, String) {
        let mut visible = String::new();
        let mut reasoning = String::new();
        for piece in self.thinking.push(text) {
            if piece.reasoning {
                reasoning.push_str(&piece.text);
            } else {
                visible.push_str(&piece.text);
            }
        }
        (visible, reasoning)
    }

    fn flush_thinking(&mut self) -> (String, String) {
        let mut visible = String::new();
        let mut reasoning = String::new();
        for piece in self.thinking.finish() {
            if piece.reasoning {
                reasoning.push_str(&piece.text);
            } else {
                visible.push_str(&piece.text);
            }
        }
        (visible, reasoning)
    }

    fn flush_for_native_tools(&mut self) -> Result<Vec<Value>> {
        let (mut text, reasoning) = self.flush_thinking();
        if self.text_tools.is_enabled() {
            if !text.is_empty() {
                let first = self.text_tools.push(&text)?;
                text = first.text;
            }
            let tail = self.text_tools.finish()?;
            text.push_str(&tail.text);
            self.text_tools.disable();
        }
        let mut delta = serde_json::Map::new();
        if !reasoning.is_empty() {
            delta.insert("reasoning_content".to_string(), Value::String(reasoning));
        }
        if !text.is_empty() {
            delta.insert("content".to_string(), Value::String(text));
        }
        if delta.is_empty() {
            Ok(Vec::new())
        } else {
            Ok(vec![self.sibling_chunk(None, Value::Object(delta), Value::Null)])
        }
    }

    pub fn push_chunk(&mut self, mut chunk: Value) -> Result<FilterOutput> {
        self.remember_envelope(&chunk);
        let choices_empty = chunk
            .get("choices")
            .and_then(Value::as_array)
            .map_or(true, |choices| choices.is_empty());
        if choices_empty {
            self.record_emit();
            return Ok(FilterOutput {
                chunks: vec![chunk],
                send_keepalive: false,
            });
        }
        if !chunk["choices"][0].is_object() {
            self.record_emit();
            return Ok(FilterOutput {
                chunks: vec![chunk],
                send_keepalive: false,
            });
        }

        let has_native_tools = chunk
            .pointer("/choices/0/delta/tool_calls")
            .and_then(Value::as_array)
            .is_some_and(|arr| !arr.is_empty());
        let has_finish = chunk
            .pointer("/choices/0/finish_reason")
            .is_some_and(|val| !val.is_null());
        let raw_content = chunk
            .pointer("/choices/0/delta/content")
            .and_then(Value::as_str)
            .map(str::to_string);

        // 1) 上游原生 delta.tool_calls：先安全冲刷残留文本并禁用 DSML，保持原生调用原样透传。
        if has_native_tools {
            let mut out = Vec::new();
            if !self.saw_native_tool_calls {
                self.saw_native_tool_calls = true;
                out.extend(self.flush_for_native_tools()?);
            }
            if let Some(content) = raw_content.filter(|s| !s.is_empty()) {
                let (visible, reasoning) = self.split_thinking(&content);
                if let Some(delta) = chunk.pointer_mut("/choices/0/delta").and_then(Value::as_object_mut) {
                    if !reasoning.is_empty() {
                        append_reasoning_field(delta, &reasoning);
                    }
                    if visible.is_empty() {
                        delta.remove("content");
                    } else {
                        delta.insert("content".to_string(), Value::String(visible));
                    }
                }
            }
            out.push(chunk);
            self.record_emit();
            return Ok(FilterOutput {
                chunks: out,
                send_keepalive: false,
            });
        }

        // 2) 空闲态纯换行 keepalive 分片原样透传，保留宿主 sse_strip_newline_chunks 开关语义。
        if !has_finish {
            if let Some(content) = raw_content.as_deref() {
                if is_pure_newline(content)
                    && self.thinking.is_idle()
                    && self.text_tools.is_idle()
                {
                    self.record_emit();
                    return Ok(FilterOutput {
                        chunks: vec![chunk],
                        send_keepalive: false,
                    });
                }
            }
        }

        // 3) 正常处理 delta.content（先思考拆解，再 DSML 解析）。
        let mut final_content = String::new();
        let mut extracted_reasoning = String::new();
        let mut dsml_calls = Vec::new();
        let mut holding_call = false;
        let mut stripped_content = false;

        if let Some(content) = raw_content.filter(|s| !s.is_empty()) {
            stripped_content = true;
            let (visible, reasoning) = self.split_thinking(&content);
            extracted_reasoning.push_str(&reasoning);
            if !visible.is_empty() {
                if !self.saw_native_tool_calls && self.text_tools.is_enabled() {
                    let parsed = self.text_tools.push(&visible)?;
                    final_content.push_str(&parsed.text);
                    dsml_calls.extend(parsed.calls);
                    holding_call = parsed.holding_call || self.text_tools.is_buffering();
                } else {
                    final_content.push_str(&visible);
                }
            } else if !self.saw_native_tool_calls && self.text_tools.is_enabled() {
                holding_call = self.text_tools.is_buffering();
            }
        }

        // 4) 若本帧携带 finish_reason，在发射 finish_reason 之前先冲刷两级状态机。
        if has_finish {
            let (tail_visible, tail_reasoning) = self.flush_thinking();
            extracted_reasoning.push_str(&tail_reasoning);
            if !self.saw_native_tool_calls && self.text_tools.is_enabled() {
                if !tail_visible.is_empty() {
                    let parsed = self.text_tools.push(&tail_visible)?;
                    final_content.push_str(&parsed.text);
                    dsml_calls.extend(parsed.calls);
                }
                let end_out = self.text_tools.finish()?;
                final_content.push_str(&end_out.text);
                dsml_calls.extend(end_out.calls);
                if self.text_tools.had_truncated_call() {
                    self.finished = true;
                    return Err(self.truncated_error());
                }
            } else {
                final_content.push_str(&tail_visible);
            }
            self.finished = true;

            let tool_calls_val = self.build_tool_calls_value(dsml_calls);
            let mut out = Vec::new();
            let mut pre_delta: Option<Value> = None;
            let has_delta_obj = chunk
                .pointer("/choices/0/delta")
                .is_some_and(Value::is_object);
            if has_delta_obj {
                if let Some(delta) = chunk
                    .pointer_mut("/choices/0/delta")
                    .and_then(Value::as_object_mut)
                {
                    if !extracted_reasoning.is_empty() {
                        append_reasoning_field(delta, &extracted_reasoning);
                    }
                    if stripped_content || !final_content.is_empty() {
                        if final_content.is_empty() {
                            delta.remove("content");
                        } else {
                            delta.insert("content".to_string(), Value::String(final_content));
                        }
                    }
                    if tool_calls_val.is_some() && !delta.is_empty() {
                        // 若同一帧既有正文/推理又有工具调用，按 OpenAI 流式顺序先发正文，再发 tool_calls，最后发 finish_reason。
                        pre_delta = Some(Value::Object(std::mem::take(delta)));
                    }
                }
            } else {
                let mut pre = serde_json::Map::new();
                if !extracted_reasoning.is_empty() {
                    pre.insert(
                        "reasoning_content".to_string(),
                        Value::String(extracted_reasoning),
                    );
                }
                if !final_content.is_empty() {
                    pre.insert("content".to_string(), Value::String(final_content));
                }
                if !pre.is_empty() {
                    pre_delta = Some(Value::Object(pre));
                }
            }
            if let Some(delta) = pre_delta {
                out.push(self.sibling_chunk(Some(&chunk), delta, Value::Null));
            }
            if let Some(tool_calls) = tool_calls_val {
                out.push(self.sibling_chunk(
                    Some(&chunk),
                    json!({ "tool_calls": tool_calls }),
                    Value::Null,
                ));
            }

            if self.emitted_dsml_tools
                && chunk
                    .pointer("/choices/0/finish_reason")
                    .and_then(Value::as_str)
                    == Some("stop")
            {
                chunk["choices"][0]["finish_reason"] = json!("tool_calls");
            }
            out.push(chunk);
            self.record_emit();
            return Ok(FilterOutput {
                chunks: out,
                send_keepalive: false,
            });
        }

        // 5) 非结束帧：更新 delta，若因剥离变成空 delta 且无 usage 则跳过该帧。
        let tool_calls_val = self.build_tool_calls_value(dsml_calls);
        let mut out = Vec::new();
        let has_usage = chunk.get("usage").is_some_and(Value::is_object);
        let delta_is_empty = if let Some(delta) =
            chunk.pointer_mut("/choices/0/delta").and_then(Value::as_object_mut)
        {
            if !extracted_reasoning.is_empty() {
                append_reasoning_field(delta, &extracted_reasoning);
            }
            if stripped_content {
                if final_content.is_empty() {
                    delta.remove("content");
                } else {
                    delta.insert("content".to_string(), Value::String(final_content));
                }
            }
            delta.is_empty()
        } else {
            false
        };

        let tool_chunk = tool_calls_val.map(|tool_calls| {
            self.sibling_chunk(
                Some(&chunk),
                json!({ "tool_calls": tool_calls }),
                Value::Null,
            )
        });
        if !stripped_content || !delta_is_empty || has_usage {
            out.push(chunk);
        }
        if let Some(tool_chunk) = tool_chunk {
            out.push(tool_chunk);
        }

        if out.is_empty() {
            let send_keepalive = self.check_keepalive(holding_call);
            Ok(FilterOutput {
                chunks: out,
                send_keepalive,
            })
        } else {
            self.record_emit();
            Ok(FilterOutput {
                chunks: out,
                send_keepalive: false,
            })
        }
    }

    pub fn finish(&mut self) -> Result<FilterOutput> {
        if self.finished {
            return Ok(FilterOutput::default());
        }
        self.finished = true;
        let (mut text, reasoning) = self.flush_thinking();
        let mut dsml_calls = Vec::new();
        if !self.saw_native_tool_calls && self.text_tools.is_enabled() {
            if !text.is_empty() {
                let first = self.text_tools.push(&text)?;
                text = first.text;
                dsml_calls.extend(first.calls);
            }
            let end_out = self.text_tools.finish()?;
            text.push_str(&end_out.text);
            dsml_calls.extend(end_out.calls);
            if self.text_tools.had_truncated_call() {
                return Err(self.truncated_error());
            }
        }
        let tool_calls_val = self.build_tool_calls_value(dsml_calls);
        let mut out = Vec::new();
        let mut delta = serde_json::Map::new();
        if !reasoning.is_empty() {
            delta.insert("reasoning_content".to_string(), Value::String(reasoning));
        }
        if !text.is_empty() {
            delta.insert("content".to_string(), Value::String(text));
        }
        if !delta.is_empty() {
            out.push(self.sibling_chunk(None, Value::Object(delta), Value::Null));
        }
        if let Some(tool_calls) = tool_calls_val {
            out.push(self.sibling_chunk(None, json!({ "tool_calls": tool_calls }), Value::Null));
        }
        if !out.is_empty() {
            self.record_emit();
        }
        Ok(FilterOutput {
            chunks: out,
            send_keepalive: false,
        })
    }
}

fn is_pure_newline(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|b| b == b'\n' || b == b'\r')
}

fn append_reasoning_field(delta: &mut serde_json::Map<String, Value>, extra: &str) {
    if extra.is_empty() {
        return;
    }
    match delta.get("reasoning_content").and_then(Value::as_str) {
        Some(existing) if !existing.is_empty() => {
            let mut merged = String::with_capacity(existing.len() + extra.len());
            merged.push_str(existing);
            merged.push_str(extra);
            delta.insert("reasoning_content".to_string(), Value::String(merged));
        }
        _ => {
            delta.insert(
                "reasoning_content".to_string(),
                Value::String(extra.to_string()),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chunk(content: &str) -> Value {
        json!({
            "id": "chatcmpl-1",
            "object": "chat.completion.chunk",
            "created": 1700000000,
            "model": "deepseek-v3",
            "choices": [{
                "index": 0,
                "delta": { "content": content },
                "finish_reason": null
            }]
        })
    }

    fn finish_chunk(reason: &str) -> Value {
        json!({
            "id": "chatcmpl-1",
            "object": "chat.completion.chunk",
            "created": 1700000000,
            "model": "deepseek-v3",
            "choices": [{
                "index": 0,
                "delta": {},
                "finish_reason": reason
            }]
        })
    }

    fn collect_text_and_reasoning(chunks: &[Value]) -> (String, String, Vec<Value>) {
        let mut text = String::new();
        let mut reasoning = String::new();
        let mut tool_calls = Vec::new();
        for c in chunks {
            if let Some(s) = c.pointer("/choices/0/delta/content").and_then(Value::as_str) {
                text.push_str(s);
            }
            if let Some(s) = c
                .pointer("/choices/0/delta/reasoning_content")
                .and_then(Value::as_str)
            {
                reasoning.push_str(s);
            }
            if let Some(arr) = c
                .pointer("/choices/0/delta/tool_calls")
                .and_then(Value::as_array)
            {
                tool_calls.extend(arr.iter().cloned());
            }
        }
        (text, reasoning, tool_calls)
    }

    #[test]
    fn splits_thinking_and_think_tags_across_arbitrary_utf8_chunks() {
        let input = "前置<thinking>深度思考中</thinking>中间\n<think>再次分析</think>\n最终答案";
        for step in [1, 2, 3, 5, 11] {
            let mut filter = ChatContentFilter::with_label(Vec::new(), "WorkBuddy");
            let mut out = Vec::new();
            let chars: Vec<char> = input.chars().collect();
            for piece in chars.chunks(step) {
                let s: String = piece.iter().collect();
                out.extend(filter.push_chunk(chunk(&s)).unwrap().chunks);
            }
            out.extend(filter.push_chunk(finish_chunk("stop")).unwrap().chunks);
            out.extend(filter.finish().unwrap().chunks);
            let (text, reasoning, tools) = collect_text_and_reasoning(&out);
            assert!(tools.is_empty(), "step={step}");
            assert_eq!(reasoning, "深度思考中再次分析", "step={step}");
            assert_eq!(text, "前置中间\n最终答案", "step={step}");
        }
    }

    #[test]
    fn keeps_thinking_tags_inside_code_fence_and_inline_code() {
        let doc = "示例：\n```xml\n<thinking>字面示例</thinking>\n```\n行内 `<think>也是示例</think>` 结束。";
        for step in [0, 1, 4, 9] {
            let mut filter = ChatContentFilter::new(Vec::new());
            let mut out = Vec::new();
            if step == 0 {
                out.extend(filter.push_chunk(chunk(doc)).unwrap().chunks);
            } else {
                let chars: Vec<char> = doc.chars().collect();
                for piece in chars.chunks(step) {
                    let s: String = piece.iter().collect();
                    out.extend(filter.push_chunk(chunk(&s)).unwrap().chunks);
                }
            }
            out.extend(filter.push_chunk(finish_chunk("stop")).unwrap().chunks);
            let (text, reasoning, tools) = collect_text_and_reasoning(&out);
            assert!(tools.is_empty());
            assert_eq!(reasoning, "", "step={step} 代码内标签不应被拆为思考");
            assert_eq!(text, doc, "step={step}");
        }
    }

    #[test]
    fn parses_dsml_variants_and_rewrites_stop_to_tool_calls() {
        let samples = [
            r#"<｜DSML｜ calls><｜DSML｜ invoke name="read_file"><｜DSML｜ parameter name="path" string="true">a.rs</｜DSML｜ parameter><｜DSML｜ parameter name="limit" string="false">10</｜DSML｜ parameter></｜DSML｜ invoke></｜DSML｜ calls>"#,
            r#"<｜DSML｜function_calls><｜DSML｜invoke name="READ_FILE"><｜DSML｜parameter name="path" string="true">b.rs</｜DSML｜parameter><｜DSML｜parameter name="recursive" string="false">true</｜DSML｜parameter></｜DSML｜invoke></｜DSML｜function_calls>"#,
            r#"<｜DSML｜tool_calls><｜DSML｜invoke name="Read_File"><｜DSML｜parameter name="opts" string="false">{"all":true}</｜DSML｜parameter></｜DSML｜invoke></｜DSML｜tool_calls>"#,
            r#"<||DSML|| calls><||DSML|| invoke name="read_file"><||DSML|| parameter name="path" string="true">c.rs</||DSML|| parameter></||DSML|| invoke></||DSML|| calls>"#,
        ];
        for (idx, sample) in samples.iter().enumerate() {
            let mut filter = ChatContentFilter::with_label(vec!["Read_File".into()], "WorkBuddy");
            let mut out = Vec::new();
            let chars: Vec<char> = sample.chars().collect();
            for piece in chars.chunks(3) {
                let s: String = piece.iter().collect();
                out.extend(filter.push_chunk(chunk(&s)).unwrap().chunks);
            }
            out.extend(filter.push_chunk(finish_chunk("stop")).unwrap().chunks);
            out.extend(filter.finish().unwrap().chunks);
            let (text, reasoning, tools) = collect_text_and_reasoning(&out);
            assert_eq!(text, "", "sample={idx}");
            assert_eq!(reasoning, "", "sample={idx}");
            assert_eq!(tools.len(), 1, "sample={idx}");
            assert_eq!(tools[0]["index"], json!(0));
            assert!(tools[0]["id"].as_str().unwrap().starts_with("call_"));
            assert_eq!(tools[0]["type"], json!("function"));
            assert_eq!(tools[0]["function"]["name"], json!("Read_File"));
            let args: Value =
                serde_json::from_str(tools[0]["function"]["arguments"].as_str().unwrap()).unwrap();
            match idx {
                0 => assert_eq!(args, json!({ "path": "a.rs", "limit": 10 })),
                1 => assert_eq!(args, json!({ "path": "b.rs", "recursive": true })),
                2 => assert_eq!(args, json!({ "opts": { "all": true } })),
                _ => assert_eq!(args, json!({ "path": "c.rs" })),
            }
            let last_finish = out
                .iter()
                .rev()
                .find_map(|c| c.pointer("/choices/0/finish_reason").and_then(Value::as_str));
            assert_eq!(last_finish, Some("tool_calls"), "sample={idx}");
        }
    }

    #[test]
    fn keeps_dsml_inside_thinking_as_reasoning_not_tool_calls() {
        let input = r#"<thinking>我准备用 <｜DSML｜calls><｜DSML｜invoke name="pwsh"><｜DSML｜parameter name="cmd" string="true">ls</｜DSML｜parameter></｜DSML｜invoke></｜DSML｜calls></thinking>完成。"#;
        let mut filter = ChatContentFilter::new(vec!["pwsh".into()]);
        let mut out = filter.push_chunk(chunk(input)).unwrap().chunks;
        out.extend(filter.push_chunk(finish_chunk("stop")).unwrap().chunks);
        let (text, reasoning, tools) = collect_text_and_reasoning(&out);
        assert!(tools.is_empty());
        assert_eq!(text, "完成。");
        assert!(reasoning.contains("DSML"));
        assert_eq!(
            out.last().unwrap().pointer("/choices/0/finish_reason"),
            Some(&json!("stop"))
        );
    }

    #[test]
    fn keeps_dsml_inside_code_fence_inline_code_and_blockquote() {
        let dsml = r#"<｜DSML｜calls><｜DSML｜invoke name="pwsh"><｜DSML｜parameter name="cmd" string="true">echo hi</｜DSML｜parameter></｜DSML｜invoke></｜DSML｜calls>"#;
        for doc in [
            format!("文档：\n```xml\n{dsml}\n```\n"),
            format!("示例 `{dsml}`。"),
            format!("> {dsml}\n"),
        ] {
            let mut filter = ChatContentFilter::new(vec!["pwsh".into()]);
            let mut out = filter.push_chunk(chunk(&doc)).unwrap().chunks;
            out.extend(filter.push_chunk(finish_chunk("stop")).unwrap().chunks);
            let (text, _, tools) = collect_text_and_reasoning(&out);
            assert!(tools.is_empty(), "不应解析示例: {doc}");
            assert_eq!(text, doc);
        }
    }

    #[test]
    fn disables_dsml_when_declared_tools_is_empty() {
        let dsml = r#"<｜DSML｜calls><｜DSML｜invoke name="pwsh"></｜DSML｜invoke></｜DSML｜calls>"#;
        let mut filter = ChatContentFilter::new(Vec::new());
        let mut out = filter.push_chunk(chunk(dsml)).unwrap().chunks;
        out.extend(filter.push_chunk(finish_chunk("stop")).unwrap().chunks);
        let (text, _, tools) = collect_text_and_reasoning(&out);
        assert!(tools.is_empty());
        assert_eq!(text, dsml);
    }

    #[test]
    fn passes_through_native_tool_calls_untouched() {
        let native = json!({
            "id": "chatcmpl-n",
            "object": "chat.completion.chunk",
            "created": 1700000001,
            "model": "gpt-4o",
            "choices": [{
                "index": 0,
                "delta": {
                    "tool_calls": [{
                        "index": 0,
                        "id": "call_native_1",
                        "type": "function",
                        "function": { "name": "pwsh", "arguments": "{\"cmd\":\"pwd\"}" }
                    }]
                },
                "finish_reason": null
            }]
        });
        let mut filter = ChatContentFilter::new(vec!["pwsh".into()]);
        let out = filter.push_chunk(native.clone()).unwrap().chunks;
        assert_eq!(out, vec![native]);
        let dsml = r#"<｜DSML｜calls><｜DSML｜invoke name="pwsh"></｜DSML｜invoke></｜DSML｜calls>"#;
        let after = filter.push_chunk(chunk(dsml)).unwrap().chunks;
        let (text, _, tools) = collect_text_and_reasoning(&after);
        assert!(tools.is_empty());
        assert_eq!(text, dsml);
    }

    #[test]
    fn passes_through_pure_newline_keepalive_when_idle() {
        let nl = chunk("\n\n");
        let mut filter = ChatContentFilter::new(vec!["pwsh".into()]);
        let out = filter.push_chunk(nl.clone()).unwrap().chunks;
        assert_eq!(out, vec![nl]);
    }

    #[test]
    fn returns_502_on_truncated_dsml_at_eof() {
        let truncated = r#"<｜DSML｜calls><｜DSML｜invoke name="pwsh"><｜DSML｜parameter name="cmd" string="true">ls"#;
        let mut filter = ChatContentFilter::with_label(vec!["pwsh".into()], "WorkBuddy");
        let _ = filter.push_chunk(chunk(truncated)).unwrap();
        let err = filter.finish().unwrap_err();
        assert_eq!(err.status, Some(502));
    }

    #[test]
    fn preserves_trailing_usage_chunk_after_rewritten_finish_reason() {
        let dsml = r#"<｜DSML｜calls><｜DSML｜invoke name="ReadFile"><｜DSML｜parameter name="path" string="true">x.txt</｜DSML｜parameter></｜DSML｜invoke></｜DSML｜calls>"#;
        let usage = json!({
            "id": "chatcmpl-1",
            "object": "chat.completion.chunk",
            "created": 1700000000,
            "model": "deepseek-v3",
            "choices": [],
            "usage": { "prompt_tokens": 12, "completion_tokens": 34, "total_tokens": 46 }
        });
        let mut filter = ChatContentFilter::new(vec!["ReadFile".into()]);
        let mut out = filter.push_chunk(chunk(dsml)).unwrap().chunks;
        out.extend(filter.push_chunk(finish_chunk("stop")).unwrap().chunks);
        out.extend(filter.push_chunk(usage.clone()).unwrap().chunks);
        out.extend(filter.finish().unwrap().chunks);
        assert_eq!(out.last(), Some(&usage));
        let finish_reason = out[out.len() - 2]
            .pointer("/choices/0/finish_reason")
            .and_then(Value::as_str);
        assert_eq!(finish_reason, Some("tool_calls"));
    }

    #[test]
    fn restores_tool_name_casing_and_keeps_string_vs_json_types() {
        let dsml = concat!(
            r#"<｜DSML｜calls>"#,
            r#"<｜DSML｜invoke name="mytool">"#,
            r#"<｜DSML｜parameter name="as_str" string="true">123</｜DSML｜parameter>"#,
            r#"<｜DSML｜parameter name="as_num" string="false">123</｜DSML｜parameter>"#,
            r#"<｜DSML｜parameter name="as_arr" string="false">[1,2]</｜DSML｜parameter>"#,
            r#"<｜DSML｜parameter name="as_null" string="false">null</｜DSML｜parameter>"#,
            r#"<｜DSML｜parameter name="bad_json" string="false">{oops</｜DSML｜parameter>"#,
            r#"</｜DSML｜invoke>"#,
            r#"</｜DSML｜calls>"#,
        );
        let mut filter = ChatContentFilter::new(vec!["MyTool".into()]);
        let mut out = filter.push_chunk(chunk(dsml)).unwrap().chunks;
        out.extend(filter.push_chunk(finish_chunk("stop")).unwrap().chunks);
        let (_, _, tools) = collect_text_and_reasoning(&out);
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0]["function"]["name"], json!("MyTool"));
        let args: Value =
            serde_json::from_str(tools[0]["function"]["arguments"].as_str().unwrap()).unwrap();
        assert_eq!(
            args,
            json!({
                "as_str": "123",
                "as_num": 123,
                "as_arr": [1, 2],
                "as_null": null,
                "bad_json": "{oops"
            })
        );
    }

    #[test]
    fn merges_extracted_reasoning_with_upstream_reasoning_content() {
        let mixed = json!({
            "id": "chatcmpl-m",
            "object": "chat.completion.chunk",
            "created": 1700000000,
            "model": "deepseek-r1",
            "choices": [{
                "index": 0,
                "delta": {
                    "role": "assistant",
                    "reasoning_content": "上游-",
                    "reasoning": "保留原样",
                    "content": "<think>内嵌</think>正文"
                },
                "finish_reason": null
            }]
        });
        let mut filter = ChatContentFilter::new(Vec::new());
        let out = filter.push_chunk(mixed).unwrap().chunks;
        assert_eq!(out.len(), 1);
        assert_eq!(out[0]["choices"][0]["delta"]["role"], json!("assistant"));
        assert_eq!(
            out[0]["choices"][0]["delta"]["reasoning_content"],
            json!("上游-内嵌")
        );
        assert_eq!(
            out[0]["choices"][0]["delta"]["reasoning"],
            json!("保留原样")
        );
        assert_eq!(out[0]["choices"][0]["delta"]["content"], json!("正文"));
    }

    #[test]
    fn preserves_role_when_content_is_consumed_by_thinking_open_tag() {
        let open = json!({
            "id": "chatcmpl-r",
            "object": "chat.completion.chunk",
            "created": 1700000000,
            "model": "deepseek-r1",
            "choices": [{
                "index": 0,
                "delta": {
                    "role": "assistant",
                    "content": "<thinking>"
                },
                "finish_reason": null
            }]
        });
        let mut filter = ChatContentFilter::new(Vec::new());
        let out = filter.push_chunk(open).unwrap().chunks;
        assert_eq!(out.len(), 1);
        assert_eq!(out[0]["choices"][0]["delta"], json!({ "role": "assistant" }));
    }

    #[test]
    fn tracks_code_fence_immediately_after_thinking_close_tag() {
        let input = "前置<thinking>先想</thinking>\n```xml\n<thinking>示例</thinking>\n```";
        let mut filter = ChatContentFilter::new(Vec::new());
        let mut out = Vec::new();
        for piece in input.chars().collect::<Vec<_>>().chunks(3) {
            let s: String = piece.iter().collect();
            out.extend(filter.push_chunk(chunk(&s)).unwrap().chunks);
        }
        out.extend(filter.push_chunk(finish_chunk("stop")).unwrap().chunks);
        let (text, reasoning, tools) = collect_text_and_reasoning(&out);
        assert!(tools.is_empty());
        assert_eq!(reasoning, "先想");
        assert_eq!(text, "前置```xml\n<thinking>示例</thinking>\n```");
    }

    #[test]
    fn orders_text_then_tool_calls_then_finish_when_same_chunk_finishes() {
        let combined = json!({
            "id": "chatcmpl-c",
            "object": "chat.completion.chunk",
            "created": 1700000000,
            "model": "deepseek-v3",
            "choices": [{
                "index": 0,
                "delta": {
                    "content": "说明<｜DSML｜calls><｜DSML｜invoke name=\"pwsh\"></｜DSML｜invoke></｜DSML｜calls>"
                },
                "finish_reason": "stop"
            }]
        });
        let mut filter = ChatContentFilter::new(vec!["pwsh".into()]);
        let out = filter.push_chunk(combined).unwrap().chunks;
        assert_eq!(out.len(), 3);
        assert_eq!(out[0]["choices"][0]["delta"], json!({ "content": "说明" }));
        assert_eq!(out[0]["choices"][0]["finish_reason"], Value::Null);
        assert_eq!(
            out[1]["choices"][0]["delta"]["tool_calls"][0]["function"]["name"],
            json!("pwsh")
        );
        assert_eq!(out[1]["choices"][0]["finish_reason"], Value::Null);
        assert_eq!(out[2]["choices"][0]["delta"], json!({}));
        assert_eq!(out[2]["choices"][0]["finish_reason"], json!("tool_calls"));
    }
}
