//! Trae output/token_usage/done → 标准Chat SSE。usage仅投影已给字段，不估算零值。
//! 首有效输出（含工具调用）即发head；开始后错误不重放。error后只收真实usage，done/EOF均不改成功。

use std::collections::HashSet;

use super::{
    errors,
    events::Event,
    text_tools::{TextToolCall, TextToolParser},
    util,
};
use agent2api_wasm_sdk::{self as sdk, json, Error, Result, Value};

pub struct Output {
    id: String,
    model: String,
    created: i64,
    pub started: bool,
    pub terminal: bool,
    pub failure: Option<Error>,
    usage: Option<Value>,
    session_id: Option<String>,
    reasoning: String,
    reasoning_chars: usize,
    last_reasoning: String,
    last_keepalive: Option<i64>,
    tools_seen: bool,
    tool_calls: Vec<ToolCall>,
    declared_tools: HashSet<String>,
    text_tools: TextToolParser,
    text_calls: Vec<TextToolCall>,
    ended: bool,
}

#[derive(Default)]
struct JsonBalance {
    braces: usize,
    brackets: usize,
    in_string: bool,
    escaped: bool,
    has_non_ws: bool,
    malformed: bool,
}

impl JsonBalance {
    fn feed(&mut self, piece: &str) {
        for byte in piece.bytes() {
            if self.in_string {
                if self.escaped {
                    self.escaped = false;
                } else if byte == b'\\' {
                    self.escaped = true;
                } else if byte == b'"' {
                    self.in_string = false;
                }
            } else {
                if !byte.is_ascii_whitespace() {
                    self.has_non_ws = true;
                }
                match byte {
                    b'"' => self.in_string = true,
                    b'{' => self.braces += 1,
                    b'}' => {
                        if self.braces == 0 {
                            self.malformed = true;
                        } else {
                            self.braces -= 1;
                        }
                    }
                    b'[' => self.brackets += 1,
                    b']' => {
                        if self.brackets == 0 {
                            self.malformed = true;
                        } else {
                            self.brackets -= 1;
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    fn maybe_complete(&self) -> bool {
        self.has_non_ws && !self.malformed && !self.in_string && self.braces == 0 && self.brackets == 0
    }
}

#[derive(Default)]
struct ToolCall {
    id: String,
    upstream_index: Option<u64>,
    name: String,
    arguments: String,
    balance: JsonBalance,
    complete: Option<bool>,
}

impl ToolCall {
    fn is_complete(&mut self) -> bool {
        if !self.balance.maybe_complete() {
            return false;
        }
        *self
            .complete
            .get_or_insert_with(|| complete_arguments(&self.arguments))
    }

    fn expects_value_position(&self) -> bool {
        !self.balance.in_string
            && matches!(
                self.arguments.trim_end().as_bytes().last(),
                Some(b':' | b',' | b'[')
            )
    }

    fn expects_delta(&self) -> bool {
        self.balance.in_string || self.expects_value_position()
    }

    fn append(&mut self, piece: &str) -> Result<()> {
        if self.arguments.len().saturating_add(piece.len()) > MAX_TOOL_BUFFER {
            return Err(Error::http(502, "Trae 工具参数超过受控缓冲大小"));
        }
        self.arguments.push_str(piece);
        self.balance.feed(piece);
        self.complete = None;
        Ok(())
    }

    fn merge_arguments(&mut self, incoming: &str) -> Result<()> {
        if incoming.is_empty() {
            return Ok(());
        }
        if self.arguments.is_empty() {
            return self.append(incoming);
        }
        // 仅忽略已完整 JSON 对象的重复快照，不因短前缀（如 `{`、`{"`）静默吞掉增量片段。
        if self.arguments == incoming && self.is_complete() {
            return Ok(());
        }
        if incoming.len() > self.arguments.len()
            && incoming.starts_with(self.arguments.as_str())
            && !self.expects_value_position()
        {
            let suffix = &incoming[self.arguments.len()..];
            return self.append(suffix);
        }
        if !self.expects_delta() && resent_arguments(&self.arguments, incoming) {
            self.arguments.clear();
            self.balance = JsonBalance::default();
            return self.append(incoming);
        }
        self.append(incoming)
    }
}

const MAX_TOOL_BUFFER: usize = 4 * 1024 * 1024;
const MAX_REASONING_BUFFER: usize = 8 * 1024 * 1024;
const TOOL_KEEPALIVE_INTERVAL_MS: i64 = 5_000;

fn has_at_least_chars(text: &str, min: usize) -> bool {
    text.len() >= min && text.chars().nth(min - 1).is_some()
}

#[allow(dead_code)]
pub(crate) fn normalize_usage(value: &Value) -> Option<Value> {
    usage(value)
}

fn usage(value: &Value) -> Option<Value> {
    let value = value
        .get("usage")
        .filter(|v| v.is_object())
        .unwrap_or(value);
    let mut out = json!({});
    for key in [
        "prompt_tokens",
        "completion_tokens",
        "total_tokens",
        "input_tokens",
        "output_tokens",
        "promptTokens",
        "completionTokens",
        "totalTokens",
        "inputTokens",
        "outputTokens",
        "reasoning_tokens",
        "cached_tokens",
        "cache_read_input_tokens",
        "cacheReadInputTokens",
        "cache_creation_input_tokens",
        "cacheCreationInputTokens",
        "prompt_cache_hit_tokens",
    ] {
        if let Some(v) = util::integer(&value[key]).filter(|v| *v >= 0) {
            out[key] = json!(v);
        }
    }
    for key in [
        "prompt_tokens_details",
        "completion_tokens_details",
        "input_tokens_details",
        "output_tokens_details",
    ] {
        let mut details = json!({});
        for field in [
            "cached_tokens",
            "cache_write_tokens",
            "reasoning_tokens",
            "audio_tokens",
            "accepted_prediction_tokens",
            "rejected_prediction_tokens",
        ] {
            if let Some(v) = value
                .get(key)
                .and_then(|d| d.get(field))
                .and_then(util::integer)
                .filter(|v| *v >= 0)
            {
                details[field] = json!(v);
            }
        }
        if details.as_object().is_some_and(|d| !d.is_empty()) {
            out[key] = details;
        }
    }
    for (target, aliases) in [
        (
            "prompt_tokens",
            &[
                "prompt_tokens",
                "input_tokens",
                "promptTokens",
                "inputTokens",
            ][..],
        ),
        (
            "completion_tokens",
            &[
                "completion_tokens",
                "output_tokens",
                "completionTokens",
                "outputTokens",
            ][..],
        ),
        ("total_tokens", &["total_tokens", "totalTokens"][..]),
        (
            "cache_read_input_tokens",
            &["cache_read_input_tokens", "cacheReadInputTokens"][..],
        ),
        (
            "cache_creation_input_tokens",
            &["cache_creation_input_tokens", "cacheCreationInputTokens"][..],
        ),
    ] {
        let mut zero = None;
        let count = aliases
            .iter()
            .filter_map(|key| util::integer(&value[*key]))
            .filter(|n| *n >= 0)
            .find(|n| {
                if *n == 0 {
                    zero = Some(0);
                    false
                } else {
                    true
                }
            })
            .or(zero);
        if let Some(count) = count {
            out[target] = json!(count);
        }
    }
    if let Some(thought) = util::integer(&value["reasoning_tokens"]).filter(|n| *n >= 0) {
        if !out["completion_tokens_details"].is_object() {
            out["completion_tokens_details"] = json!({});
        }
        if out["completion_tokens_details"]["reasoning_tokens"].is_null() {
            out["completion_tokens_details"]["reasoning_tokens"] = json!(thought);
        }
    }
    let read = [
        out.pointer("/prompt_tokens_details/cached_tokens"),
        out.pointer("/input_tokens_details/cached_tokens"),
        out.get("cache_read_input_tokens"),
        out.get("cached_tokens"),
        out.get("prompt_cache_hit_tokens"),
    ]
    .into_iter()
    .flatten()
    .filter_map(util::integer)
    .filter(|n| *n >= 0)
    .max();
    if let Some(read) = read {
        if !out["prompt_tokens_details"].is_object() {
            out["prompt_tokens_details"] = json!({});
        }
        out["prompt_tokens_details"]["cached_tokens"] = json!(read);
    }
    if let Some((prompt, completion)) = out["prompt_tokens"]
        .as_i64()
        .zip(out["completion_tokens"].as_i64())
    {
        out["total_tokens"] = json!(out["total_tokens"]
            .as_i64()
            .unwrap_or(0)
            .max(prompt.saturating_add(completion)));
    }
    let known = [
        "cache_read_input_tokens",
        "cache_creation_input_tokens",
        "cached_tokens",
        "prompt_cache_hit_tokens",
    ]
    .iter()
    .any(|key| out.get(*key).is_some())
        || out
            .pointer("/prompt_tokens_details/cached_tokens")
            .is_some()
        || out.pointer("/input_tokens_details/cached_tokens").is_some()
        || out
            .pointer("/prompt_tokens_details/cache_write_tokens")
            .is_some();
    if !known && out.as_object().is_some_and(|fields| !fields.is_empty()) {
        out["magpie_cache_unknown"] = json!(true);
    }
    out.as_object()
        .filter(|v| !v.is_empty())
        .map(|_| out.clone())
}

fn merge_usage(previous: Option<Value>, incoming: Value) -> Value {
    let mut previous = previous.unwrap_or_else(|| json!({}));
    if incoming.get("prompt_tokens").is_some() || incoming.get("completion_tokens").is_some() {
        previous
            .as_object_mut()
            .map(|fields| fields.remove("total_tokens"));
    }
    let names_cache = incoming.get("cache_read_input_tokens").is_some()
        || incoming.get("cache_creation_input_tokens").is_some()
        || incoming.get("cached_tokens").is_some()
        || incoming.get("prompt_cache_hit_tokens").is_some()
        || incoming
            .pointer("/prompt_tokens_details/cached_tokens")
            .is_some()
        || incoming
            .pointer("/input_tokens_details/cached_tokens")
            .is_some();
    if names_cache {
        previous
            .as_object_mut()
            .map(|fields| fields.remove("magpie_cache_unknown"));
    }
    for (key, value) in incoming.as_object().into_iter().flatten() {
        if value.is_object() {
            if !previous[key].is_object() {
                previous[key] = json!({});
            }
            for (field, value) in value.as_object().into_iter().flatten() {
                previous[key][field] = value.clone();
            }
        } else {
            previous[key] = value.clone();
        }
    }
    if let Some((prompt, completion)) = previous["prompt_tokens"]
        .as_i64()
        .zip(previous["completion_tokens"].as_i64())
    {
        previous["total_tokens"] = json!(previous["total_tokens"]
            .as_i64()
            .unwrap_or(0)
            .max(prompt.saturating_add(completion)));
    }
    // 末帧明确上报的零覆盖旧读数；没有上报的项仍保留，不能估算成零。
    previous
}

fn complete_arguments(value: &str) -> bool {
    value.trim_start().starts_with('{')
        && serde_json::from_str::<Value>(value).is_ok_and(|parsed| parsed.is_object())
}

fn first_argument_key(value: &str) -> Option<&str> {
    let value = value
        .trim_start()
        .strip_prefix('{')?
        .trim_start()
        .strip_prefix('"')?;
    let mut escaped = false;
    for (index, byte) in value.bytes().enumerate() {
        match byte {
            b'"' if !escaped => {
                return value[index + 1..]
                    .trim_start()
                    .starts_with(':')
                    .then_some(&value[..index]);
            }
            b'\\' if !escaped => escaped = true,
            _ => escaped = false,
        }
    }
    None
}

fn resent_arguments(current: &str, incoming: &str) -> bool {
    let Some(key) = first_argument_key(current) else {
        return false;
    };
    // 新增片段本身也可能是合法 JSON；整包重发必须是同一首字段的完整对象。
    first_argument_key(incoming) == Some(key)
        && complete_arguments(incoming)
        && !complete_arguments(&(current.to_owned() + incoming))
}

impl Output {
    #[allow(dead_code)]
    pub fn new(model: &str) -> Result<Self> {
        Self::with_tools(model, HashSet::new())
    }

    pub fn with_tools(model: &str, declared_tools: HashSet<String>) -> Result<Self> {
        let text_tools = if declared_tools.is_empty() {
            TextToolParser::disabled()
        } else {
            TextToolParser::new(declared_tools.iter().cloned())
        };
        Ok(Self {
            id: format!("chatcmpl-{}", util::random_hex(16)?),
            model: model.into(),
            created: util::now()? / 1000,
            started: false,
            terminal: false,
            failure: None,
            usage: None,
            session_id: None,
            reasoning: String::new(),
            reasoning_chars: 0,
            last_reasoning: String::new(),
            last_keepalive: None,
            tools_seen: false,
            tool_calls: Vec::new(),
            declared_tools,
            text_tools,
            text_calls: Vec::new(),
            ended: false,
        })
    }

    fn head(&mut self) -> Result<()> {
        if !self.started {
            sdk::stream_head(200)?;
            self.started = true;
        }
        Ok(())
    }

    fn frame(&mut self, delta: Value, finish: Option<&str>, only_usage: bool) -> Result<()> {
        let choices = if only_usage {
            json!([])
        } else {
            json!([{ "index": 0, "delta": delta, "finish_reason": finish }])
        };
        let mut frame = json!({ "id": self.id, "object": "chat.completion.chunk", "created": self.created,
            "model": self.model, "choices": choices });
        if let Some(usage) = self.usage.take() {
            frame["usage"] = usage;
        }
        self.head()?;
        self.last_keepalive = None;
        sdk::stream_event(&frame)
    }

    fn keepalive_for_tools(&mut self) -> Result<()> {
        if !self.started {
            self.head()?;
            sdk::stream_bytes(b": keepalive\n\n")?;
            self.last_keepalive = Some(util::now()?);
            return Ok(());
        }
        let now = util::now()?;
        match self.last_keepalive {
            None => self.last_keepalive = Some(now),
            Some(last) if now.saturating_sub(last) >= TOOL_KEEPALIVE_INTERVAL_MS => {
                sdk::stream_bytes(b": keepalive\n\n")?;
                self.last_keepalive = Some(now);
            }
            Some(_) => {}
        }
        Ok(())
    }

    fn reasoning(&mut self, incoming: String) -> Result<String> {
        if incoming.is_empty() {
            self.last_reasoning.clear();
            return Ok(String::new());
        }
        if incoming.len() > MAX_REASONING_BUFFER {
            return Err(Error::http(502, "Trae 思考流超过受控缓冲大小"));
        }
        let duplicate = (incoming == self.last_reasoning && has_at_least_chars(&incoming, 8))
            || (self.reasoning_chars >= 16
                && has_at_least_chars(&incoming, 16)
                && self.reasoning.ends_with(&incoming));
        self.last_reasoning.clone_from(&incoming);
        if duplicate {
            return Ok(String::new());
        }
        let delta = if self.reasoning_chars >= 16 {
            match incoming.strip_prefix(&self.reasoning) {
                Some(rest) => rest.to_string(),
                None => incoming,
            }
        } else {
            incoming
        };
        if self.reasoning.len().saturating_add(delta.len()) > MAX_REASONING_BUFFER {
            return Err(Error::http(502, "Trae 思考流超过受控缓冲大小"));
        }
        if self.reasoning_chars < 16 {
            self.reasoning_chars += delta.chars().take(16 - self.reasoning_chars).count();
        }
        self.reasoning.push_str(&delta);
        Ok(delta)
    }

    pub fn fail(&mut self, error: Error) -> Result<()> {
        if self.failure.is_none() {
            if self.started {
                sdk::stream_event(&errors::stream(&error))?;
            }
            self.failure = Some(error);
        }
        Ok(())
    }

    fn observe_tools(&mut self, value: Value) -> Result<bool> {
        let calls = match value {
            Value::Array(calls) => calls,
            Value::Object(_) => vec![value],
            _ => return Err(Error::http(502, "Trae 工具调用片段格式无效")),
        };
        if calls.len() > 512 {
            return Err(Error::http(502, "Trae 工具数量超过限制"));
        }
        if calls.is_empty() {
            return Ok(false);
        }
        for call in calls {
            if !call.is_object() {
                return Err(Error::http(502, "Trae 工具调用片段不是对象"));
            }
            let function = call
                .get("function_call")
                .or_else(|| call.get("function"))
                .unwrap_or(&call);
            if !function.is_object() {
                return Err(Error::http(502, "Trae 工具参数格式无效"));
            }
            let id = util::text(&call, &["id", "tool_call_id"]);
            let name = util::text(function, &["name"]);
            if id.len() > 1024
                || name.len() > 512
                || id.chars().chain(name.chars()).any(char::is_control)
            {
                return Err(Error::http(502, "Trae 工具名称或标识无效"));
            }
            let upstream_index = match call.get("index") {
                None | Some(Value::Null) => None,
                Some(value) => Some(
                    value
                        .as_u64()
                        .filter(|index| *index <= 4096)
                        .ok_or_else(|| Error::http(502, "Trae 工具索引无效"))?,
                ),
            };
            let arguments = function
                .get("arguments")
                .or_else(|| function.get("args"))
                .or_else(|| call.get("params"))
                .or_else(|| call.get("input"))
                .or_else(|| call.get("parameters"));
            let arguments = match arguments {
                None | Some(Value::Null) => String::new(),
                Some(Value::String(text)) => text.clone(),
                Some(value) => value.to_string(),
            };
            if arguments.len() > MAX_TOOL_BUFFER {
                return Err(Error::http(502, "Trae 工具参数过长"));
            }
            let by_id = (!id.is_empty())
                .then(|| self.tool_calls.iter().position(|old| old.id == id))
                .flatten();
            let by_index = upstream_index.and_then(|index| {
                self.tool_calls
                    .iter()
                    .position(|old| old.upstream_index == Some(index))
            });
            if by_id.zip(by_index).is_some_and(|(id, index)| id != index) {
                return Err(Error::http(502, "Trae 工具片段标识冲突"));
            }
            let index = by_id.or(by_index).or_else(|| {
                if !id.is_empty() || upstream_index.is_some() {
                    return None;
                }
                self.tool_calls.iter_mut().rposition(|old| {
                    (name.is_empty() || old.name == name) && !old.is_complete()
                })
            });
            let index = match index {
                Some(index) => index,
                None => {
                    if name.is_empty() && id.is_empty() && upstream_index.is_none() {
                        return Err(Error::http(502, "Trae 工具片段没有可确定的归属"));
                    }
                    if self.tool_calls.len() >= 512 {
                        return Err(Error::http(502, "Trae 工具数量超过限制"));
                    }
                    self.tool_calls.push(ToolCall::default());
                    self.tool_calls.len() - 1
                }
            };
            let target = &mut self.tool_calls[index];
            if !id.is_empty() {
                if !target.id.is_empty() && target.id != id {
                    return Err(Error::http(502, "Trae 工具ID已变化"));
                }
                target.id = id;
            }
            if let Some(index) = upstream_index {
                if target.upstream_index.is_some_and(|old| old != index) {
                    return Err(Error::http(502, "Trae 工具索引已变化"));
                }
                target.upstream_index = Some(index);
            }
            if !name.is_empty() {
                if target.name.is_empty() || name.starts_with(target.name.as_str()) {
                    target.name = name;
                } else if !target.name.starts_with(&name) {
                    target.name.push_str(&name);
                }
            }
            target.merge_arguments(&arguments)?;
            if self
                .tool_calls
                .iter()
                .map(|call| call.arguments.len() + call.name.len() + call.id.len())
                .sum::<usize>()
                > MAX_TOOL_BUFFER
            {
                return Err(Error::http(502, "Trae 全部工具参数超过受控缓冲大小"));
            }
        }
        Ok(true)
    }

    fn flush_tools(&mut self) -> Result<()> {
        let mut calls = Vec::new();
        for (index, call) in self.tool_calls.iter_mut().enumerate() {
            if call.name.is_empty() {
                return Err(Error::http(502, "Trae 工具调用缺少名称"));
            }
            if call.arguments.is_empty() {
                call.arguments = "{}".into();
            }
            if !complete_arguments(&call.arguments) {
                return Err(Error::http(
                    502,
                    "Trae 工具参数在完成前被截断，未提交不完整调用",
                ));
            }
            if call.id.is_empty() {
                call.id = format!("call_{}", util::random_hex(12)?);
            }
            calls.push(json!({ "index": index, "id": call.id, "type": "function",
                "function": { "name": call.name, "arguments": call.arguments } }));
        }
        if !calls.is_empty() {
            self.tools_seen = true;
            self.frame(json!({ "tool_calls": calls }), None, false)?;
        }
        Ok(())
    }

    #[allow(dead_code)]
    pub fn apply(&mut self, event: Event) -> Result<()> {
        self.apply_with_backfill(event, |_, _, _| None)
    }

    pub fn apply_with_backfill(
        &mut self,
        event: Event,
        mut backfill: impl FnMut(&str, i64, i64) -> Option<SessionCacheUsage>,
    ) -> Result<()> {
        if self.terminal {
            return Ok(());
        }
        match event {
            Event::Error(error) => self.fail(error)?,
            Event::Other => {}
            Event::Metadata { session_id } => {
                if !session_id.is_empty() {
                    self.session_id = Some(session_id);
                }
            }
            Event::Usage(value) => {
                if let Some(value) = usage(&value) {
                    self.usage = Some(merge_usage(self.usage.take(), value));
                }
            }
            Event::Output {
                text,
                reasoning,
                tools,
            } if self.failure.is_none() => {
                let mut delta = json!({});
                let mut holding_text_tool = false;
                if !text.is_empty() {
                    let parsed = self.text_tools.push(&text)?;
                    if !parsed.text.is_empty() {
                        delta["content"] = json!(parsed.text);
                    }
                    if !parsed.calls.is_empty() {
                        self.text_calls.extend(parsed.calls);
                        holding_text_tool = true;
                    } else if parsed.holding_call {
                        holding_text_tool = true;
                    }
                }
                let reasoning = self.reasoning(reasoning)?;
                if !reasoning.is_empty() {
                    delta["reasoning_content"] = json!(reasoning);
                }
                let saw_tools = if let Some(tools) = tools {
                    self.observe_tools(tools)?
                } else {
                    false
                };
                if delta.as_object().is_some_and(|v| !v.is_empty()) {
                    self.frame(delta, None, false)?;
                } else if saw_tools || holding_text_tool {
                    self.keepalive_for_tools()?;
                }
            }
            Event::Output { .. } => {}
            Event::Done {
                reason,
                usage: final_usage,
            } => {
                if let Some(value) = final_usage.as_ref().and_then(usage) {
                    self.usage = Some(merge_usage(self.usage.take(), value));
                }
                self.terminal = true;
                if matches!(reason.as_str(), "content_filter" | "safety") {
                    self.fail(errors::upstream(
                        403,
                        &json!({ "providerCode": "trae_content_blocked" }),
                    ))?;
                } else if !matches!(
                    reason.as_str(),
                    "stop" | "tool_calls" | "function_call" | "length"
                ) {
                    self.fail(Error::http(502, "Trae 未给出可识别的结束原因"))?;
                }
                if self.failure.is_none() {
                    match self.text_tools.finish() {
                        Ok(tail) => {
                            if !tail.text.is_empty() {
                                self.frame(json!({ "content": tail.text }), None, false)?;
                            }
                            self.text_calls.extend(tail.calls);
                        }
                        Err(error) => self.fail(error)?,
                    }
                }
                if self.failure.is_none() && self.tool_calls.is_empty() {
                    for call in std::mem::take(&mut self.text_calls) {
                        let Some(matched) = self
                            .declared_tools
                            .iter()
                            .find(|name| name.eq_ignore_ascii_case(&call.name))
                            .cloned()
                        else {
                            continue;
                        };
                        let args = if call.arguments.is_object() {
                            call.arguments.to_string()
                        } else {
                            "{}".to_string()
                        };
                        let mut tc = ToolCall {
                            id: String::new(),
                            upstream_index: None,
                            name: matched,
                            arguments: String::new(),
                            balance: JsonBalance::default(),
                            complete: None,
                        };
                        if let Err(error) = tc.append(&args) {
                            self.fail(error)?;
                            break;
                        }
                        self.tool_calls.push(tc);
                    }
                }
                if self.failure.is_none()
                    && self.tool_calls.is_empty()
                    && self.text_tools.had_truncated_call()
                {
                    self.fail(Error::http(
                        502,
                        "Trae 工具调用在完成前被截断，未提交不完整调用",
                    ))?;
                }
                if self.failure.is_none() {
                    if let Err(error) = self.flush_tools() {
                        self.fail(error)?;
                    }
                }
                if self.failure.is_none() && !self.started {
                    self.fail(Error::http(502, "Trae 结束前没有返回有效回答"))?;
                }
                if self.failure.is_none() {
                    if let Some((session_id, input_tokens, output_tokens)) =
                        self.cache_backfill_target()
                    {
                        if let Some(candidate) = backfill(&session_id, input_tokens, output_tokens)
                        {
                            if let Some(usage) = self.usage.as_mut() {
                                apply_session_cache_backfill(usage, &candidate);
                            }
                        }
                    }
                    let reason = if reason == "stop" && self.tools_seen {
                        "tool_calls"
                    } else {
                        &reason
                    };
                    self.frame(json!({}), Some(reason), false)?;
                } else if self.started && self.usage.is_some() {
                    self.frame(json!({}), None, true)?;
                }
                if self.started {
                    sdk::stream_bytes(b"data: [DONE]\n\n")?;
                }
            }
        }
        Ok(())
    }

    pub fn observed_tools(&self) -> bool {
        !self.tool_calls.is_empty() || !self.text_calls.is_empty()
    }

    fn cache_backfill_target(&self) -> Option<(String, i64, i64)> {
        if self.failure.is_some() {
            return None;
        }
        let session_id = self.session_id.as_deref().filter(|id| !id.is_empty())?;
        let usage = self.usage.as_ref()?;
        let (input, output) = zero_cache_read_tokens(usage)?;
        Some((session_id.to_string(), input, output))
    }

    pub fn end(&mut self) -> Result<()> {
        if self.ended {
            return self.failure.clone().map_or(Ok(()), Err);
        }
        self.ended = true;
        if !self.terminal {
            self.fail(
                Error::http(502, "Trae 上游未给出完成事件即中断，回答可能不完整")
                    .with_code("trae_missing_terminal"),
            )?;
            if self.started {
                if self.usage.is_some() {
                    self.frame(json!({}), None, true)?;
                }
                sdk::stream_bytes(b"data: [DONE]\n\n")?;
            }
        }
        match self.failure.clone() {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct SessionCacheUsage {
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cache_read_tokens: i64,
    pub cache_write_tokens: Option<i64>,
    pub credits: Option<f64>,
}

fn positive_credit(usage: &Value) -> bool {
    usage
        .get("credit")
        .and_then(Value::as_f64)
        .is_some_and(|c| c.is_finite() && c > 0.0)
}

fn current_cached_read(usage: &Value) -> Option<i64> {
    [
        usage.pointer("/prompt_tokens_details/cached_tokens"),
        usage.get("cache_read_input_tokens"),
        usage.get("cached_tokens"),
        usage.get("prompt_cache_hit_tokens"),
    ]
    .into_iter()
    .flatten()
    .filter_map(util::integer)
    .max()
}

#[allow(dead_code)]
pub(crate) fn zero_cache_read_tokens(usage: &Value) -> Option<(i64, i64)> {
    let input = usage
        .get("prompt_tokens")
        .and_then(util::integer)
        .filter(|n| *n > 0)?;
    let output = usage
        .get("completion_tokens")
        .and_then(util::integer)
        .filter(|n| *n >= 0)?;
    let cached = current_cached_read(usage);
    // 当缓存字段缺失（None）或为 0，或尚未写入真实积分时均允许查询账单回填；
    // 真正回填时绝不覆盖已有正数缓存读数或已有正数积分。
    let needs_cache = cached.is_none() || cached == Some(0);
    (needs_cache || !positive_credit(usage)).then_some((input, output))
}

/// 核对上游会话账单读数是否与本轮 SSE 累计用量匹配（带多轮入账容差，防跨会话串数据）。
#[allow(dead_code)]
pub fn session_cache_matches(
    candidate: &SessionCacheUsage,
    expected_input: i64,
    expected_output: i64,
) -> bool {
    if expected_input <= 0 || expected_output < 0 {
        return false;
    }
    if candidate.input_tokens <= 0 || candidate.output_tokens < 0 {
        return false;
    }
    if candidate.cache_read_tokens < 0 || candidate.cache_read_tokens > candidate.input_tokens {
        return false;
    }
    let out_tol = (expected_output / 20).saturating_add(16) as u64;
    if candidate.output_tokens.abs_diff(expected_output) > out_tol {
        return false;
    }
    let min_in = expected_input.saturating_sub(expected_input / 20);
    let max_in = expected_input
        .saturating_mul(2)
        .saturating_add(65_536);
    candidate.input_tokens >= min_in && candidate.input_tokens <= max_in
}

pub fn parse_session_usage(document: &Value, expected_session_id: &str) -> Option<SessionCacheUsage> {
    if expected_session_id.is_empty() {
        return None;
    }
    let root = document
        .get("data")
        .filter(|v| v.is_object())
        .unwrap_or(document);
    let session = root
        .get("user_usage_group_by_session")
        .or_else(|| root.get("userUsageGroupBySession"))?
        .as_object()?;
    if let Some(actual_id) = session
        .get("session_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        if actual_id != expected_session_id {
            return None;
        }
    }
    let extra = session
        .get("extra_info")
        .or_else(|| session.get("extraInfo"))?
        .as_object()?;
    let input_tokens = extra
        .get("input_token")
        .or_else(|| extra.get("inputToken"))
        .and_then(util::integer)
        .filter(|n| *n > 0)?;
    let output_tokens = extra
        .get("output_token")
        .or_else(|| extra.get("outputToken"))
        .and_then(util::integer)
        .filter(|n| *n >= 0)?;
    let cache_read_tokens = extra
        .get("cache_read_token")
        .or_else(|| extra.get("cacheReadToken"))
        .and_then(util::integer)
        .filter(|n| *n >= 0 && *n <= input_tokens)?;
    let cache_write_tokens = extra
        .get("cache_write_token")
        .or_else(|| extra.get("cacheWriteToken"))
        .and_then(util::integer)
        .filter(|n| *n >= 0);
    let credits = session
        .get("credits_float")
        .or_else(|| session.get("creditsFloat"))
        .and_then(|v| match v {
            Value::Number(n) => n.as_f64(),
            Value::String(s) => s.trim().parse::<f64>().ok(),
            _ => None,
        })
        .filter(|c| c.is_finite() && *c >= 0.0);
    Some(SessionCacheUsage {
        input_tokens,
        output_tokens,
        cache_read_tokens,
        cache_write_tokens,
        credits,
    })
}

pub fn apply_session_cache_backfill(usage: &mut Value, candidate: &SessionCacheUsage) -> bool {
    let Some(input) = usage
        .get("prompt_tokens")
        .and_then(util::integer)
        .filter(|n| *n > 0)
    else {
        return false;
    };
    let Some(output) = usage
        .get("completion_tokens")
        .and_then(util::integer)
        .filter(|n| *n >= 0)
    else {
        return false;
    };
    if !session_cache_matches(candidate, input, output) {
        return false;
    }

    let mut updated = false;
    // 积分写入与缓存是否命中解耦：冷请求（cache_read_tokens == 0）同样写入真实扣费积分。
    if let Some(credits) = candidate.credits.filter(|c| c.is_finite() && *c >= 0.0) {
        if !positive_credit(usage) {
            usage["credit"] = json!(credits);
            updated = true;
        }
    }

    let existing_cached = current_cached_read(usage);
    let needs_cache = existing_cached.is_none() || existing_cached == Some(0);
    if needs_cache && candidate.cache_read_tokens > 0 {
        if candidate.input_tokens > input {
            usage["prompt_tokens"] = json!(candidate.input_tokens);
            usage["total_tokens"] = json!(candidate.input_tokens.saturating_add(output));
        }
        usage["cache_read_input_tokens"] = json!(candidate.cache_read_tokens);
        if !usage["prompt_tokens_details"].is_object() {
            usage["prompt_tokens_details"] = json!({});
        }
        usage["prompt_tokens_details"]["cached_tokens"] = json!(candidate.cache_read_tokens);
        usage
            .as_object_mut()
            .map(|fields| fields.remove("magpie_cache_unknown"));
        updated = true;
    }
    if needs_cache {
        if let Some(write_tokens) = candidate.cache_write_tokens.filter(|n| *n > 0) {
            let existing_write = usage
                .pointer("/prompt_tokens_details/cache_write_tokens")
                .or_else(|| usage.get("cache_creation_input_tokens"))
                .and_then(util::integer)
                .unwrap_or(0);
            if existing_write == 0 {
                usage["cache_creation_input_tokens"] = json!(write_tokens);
                if !usage["prompt_tokens_details"].is_object() {
                    usage["prompt_tokens_details"] = json!({});
                }
                usage["prompt_tokens_details"]["cache_write_tokens"] = json!(write_tokens);
                updated = true;
            }
        }
    }
    updated
}

#[cfg(test)]
mod tests {
    use super::*;

    fn merge(pieces: &[&str]) -> ToolCall {
        let mut call = ToolCall::default();
        for piece in pieces {
            call.merge_arguments(piece).expect("merge should succeed");
        }
        call
    }

    #[test]
    fn merges_pure_deltas_and_preserves_nested_and_snapshot_cases() {
        for (pieces, expected) in [
            (
                &[
                    r#"{"command":"gh repo list | head -5", "description": "#,
                    r#""核实三个仓库的归属与默认分支""#,
                    "}",
                ][..],
                r#"{"command":"gh repo list | head -5", "description": "核实三个仓库的归属与默认分支"}"#,
            ),
            (&[r#"{"questions":["#, "{", r#""q":"hi"}]}"#][..], r#"{"questions":[{"q":"hi"}]}"#),
            (&[r#"{"command":"awk '"#, "{", r#"print $1}'"}"#][..], r#"{"command":"awk '{print $1}'"}"#),
            (&[r#"{"data": "#, r#"{"data": 1}"#, "}"][..], r#"{"data": {"data": 1}}"#),
            (&[r#"{"data":"#, r#"{"data":1}"#, "}"][..], r#"{"data":{"data":1}}"#),
            (&[r#"{"data":"#, r#"{"data":1,"#, r#""b":2}}"#][..], r#"{"data":{"data":1,"b":2}}"#),
            (&[r#"{"items":["#, r#"{"items":1}"#, "]}"][..], r#"{"items":[{"items":1}]}"#),
            (&[r#"{"a":1}"#, r#"{"a":1}"#][..], r#"{"a":1}"#),
            (&[r#"{"cmd":"ls"#, r#"{"cmd":"ls -la"}"#][..], r#"{"cmd":"ls -la"}"#),
            (&[r#"{"a": 1}"#, r#"{"a":1,"b":2}"#][..], r#"{"a":1,"b":2}"#),
        ] {
            let call = merge(pieces);
            assert_eq!(call.arguments, expected);
            assert!(complete_arguments(&call.arguments));
        }
        assert_eq!(merge(&["{", "{"]).arguments, "{{");
        assert_eq!(merge(&["{\"", "{\""]).arguments, "{\"{\"");
    }

    #[test]
    fn rejects_non_object_arguments_in_complete_check_and_flush() {
        for scalar in [r#""str""#, "123", "true", "null", "[1,2]"] {
            assert!(!complete_arguments(scalar));
            assert!(!merge(&[scalar]).is_complete());
            let mut out = Output {
                id: "t".into(), model: "m".into(), created: 0, started: false, terminal: false,
                failure: None, usage: None, session_id: None, reasoning: String::new(), reasoning_chars: 0,
                last_reasoning: String::new(), last_keepalive: None, tools_seen: false, ended: false,
                tool_calls: vec![ToolCall { name: "Bash".into(), arguments: scalar.into(), ..ToolCall::default() }],
                declared_tools: HashSet::new(),
                text_tools: TextToolParser::disabled(),
                text_calls: Vec::new(),
            };
            assert_eq!(out.flush_tools().expect_err("non-object must fail").status, Some(502));
        }
    }

    #[test]
    fn normalizes_cache_read_input_tokens_into_prompt_tokens_details() {
        let normalized = usage(&json!({
            "prompt_tokens": 5120,
            "completion_tokens": 12,
            "cache_read_input_tokens": 0,
            "cache_creation_input_tokens": 0
        }))
        .expect("usage 应成功归一化");
        assert_eq!(normalized["cache_read_input_tokens"], json!(0));
        assert_eq!(normalized["prompt_tokens_details"]["cached_tokens"], json!(0));
    }

    #[test]
    fn parses_and_applies_session_usage_backfill_with_credits_and_missing_cache() {
        let doc = json!({
            "user_usage_group_by_session": {
                "session_id": "sess-abc",
                "credits_float": 0.18,
                "extra_info": {
                    "input_token": 5120,
                    "output_token": 12,
                    "cache_read_token": 4096,
                    "cache_write_token": 128
                }
            }
        });
        assert!(parse_session_usage(&doc, "sess-other").is_none());
        let parsed = parse_session_usage(&doc, "sess-abc").expect("应解析合法会话用量");
        assert_eq!(parsed.cache_read_tokens, 4096);
        assert_eq!(parsed.cache_write_tokens, Some(128));
        assert_eq!(parsed.credits, Some(0.18));

        let mut u = usage(&json!({
            "prompt_tokens": 5120,
            "completion_tokens": 12,
            "cache_read_input_tokens": 0
        }))
        .unwrap();
        assert!(apply_session_cache_backfill(&mut u, &parsed));
        assert_eq!(u["cache_read_input_tokens"], json!(4096));
        assert_eq!(u["prompt_tokens_details"]["cached_tokens"], json!(4096));
        assert_eq!(u["cache_creation_input_tokens"], json!(128));
        assert_eq!(u["prompt_tokens_details"]["cache_write_tokens"], json!(128));
        assert_eq!(u["credit"], json!(0.18));

        // SSE 未上报缓存字段（None）且多轮账单输入略高时，同样回填并校正 prompt_tokens。
        let mut missing_cache = usage(&json!({
            "prompt_tokens": 3370,
            "completion_tokens": 100
        }))
        .unwrap();
        assert!(zero_cache_read_tokens(&missing_cache).is_some());
        let multi = SessionCacheUsage {
            input_tokens: 6915,
            output_tokens: 104,
            cache_read_tokens: 5504,
            cache_write_tokens: None,
            credits: Some(0.28),
        };
        assert!(apply_session_cache_backfill(&mut missing_cache, &multi));
        assert_eq!(missing_cache["prompt_tokens"], json!(6915));
        assert_eq!(missing_cache["total_tokens"], json!(7015));
        assert_eq!(missing_cache["cache_read_input_tokens"], json!(5504));
        assert_eq!(missing_cache["credit"], json!(0.28));

        // 冷请求（cache_read_tokens == 0）也正常写入 credit。
        let mut cold = usage(&json!({
            "prompt_tokens": 10000,
            "completion_tokens": 50,
            "cache_read_input_tokens": 0
        }))
        .unwrap();
        let cold_bill = SessionCacheUsage {
            input_tokens: 10000,
            output_tokens: 50,
            cache_read_tokens: 0,
            cache_write_tokens: None,
            credits: Some(0.63),
        };
        assert!(apply_session_cache_backfill(&mut cold, &cold_bill));
        assert_eq!(cold["credit"], json!(0.63));
        assert_eq!(cold["cache_read_input_tokens"], json!(0));
    }

    #[test]
    fn backfill_never_overwrites_nonzero_cache_or_mismatched_tokens() {
        let candidate = SessionCacheUsage {
            input_tokens: 5120,
            output_tokens: 12,
            cache_read_tokens: 4096,
            cache_write_tokens: None,
            credits: None,
        };
        let mut nonzero = usage(&json!({
            "prompt_tokens": 5120,
            "completion_tokens": 12,
            "cache_read_input_tokens": 1024
        }))
        .unwrap();
        assert!(!apply_session_cache_backfill(&mut nonzero, &candidate));
        assert_eq!(nonzero["prompt_tokens_details"]["cached_tokens"], json!(1024));

        // 已有非零缓存但缺 credit 时，只补 credit、绝不覆写缓存。
        let with_credit = SessionCacheUsage {
            credits: Some(0.42),
            ..candidate.clone()
        };
        assert!(apply_session_cache_backfill(&mut nonzero, &with_credit));
        assert_eq!(nonzero["prompt_tokens_details"]["cached_tokens"], json!(1024));
        assert_eq!(nonzero["credit"], json!(0.42));

        // 账单尚未齐账（首轮部分账单）或输出差超容差时，既不写缓存也不写积分。
        let mut mismatched = usage(&json!({
            "prompt_tokens": 44_080,
            "completion_tokens": 304,
            "cache_read_input_tokens": 0
        }))
        .unwrap();
        let partial = SessionCacheUsage {
            input_tokens: 21_777,
            output_tokens: 147,
            cache_read_tokens: 20_000,
            cache_write_tokens: None,
            credits: Some(0.11),
        };
        assert!(!apply_session_cache_backfill(&mut mismatched, &partial));
        assert_eq!(mismatched["prompt_tokens_details"]["cached_tokens"], json!(0));
        assert!(mismatched.get("credit").is_none());
    }
}
