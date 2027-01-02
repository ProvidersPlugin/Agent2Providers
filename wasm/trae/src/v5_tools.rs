//! Trae CN v5 流式辅助工具：SSE 帧解码、工具名解析、`ToolSearch` 文本构造、
//! 嵌套参数分片深合并与多步用量累计。

use std::collections::HashSet;

use agent2api_wasm_sdk::{json, Error, Result, Value};

use super::{agent_v3_tools::OfferedTool, stream::normalize_usage, util};

const MAX_EVENT_BYTES: usize = 1024 * 1024;
const MAX_HISTORY_EVENT_BYTES: usize = 32 * 1024 * 1024;

#[derive(Default)]
pub struct V5SseDecoder {
    line: Vec<u8>,
    event: String,
    data: String,
    skip_lf: bool,
    bytes: usize,
}

impl V5SseDecoder {
    fn current_event_limit(&self) -> usize {
        let ev = self.event.trim();
        if ev.is_empty() || ev.eq_ignore_ascii_case("history") {
            MAX_HISTORY_EVENT_BYTES
        } else {
            MAX_EVENT_BYTES
        }
    }

    fn event_too_large() -> Error {
        Error::http(502, "Trae v5 单个流式事件超过大小限制").with_code("trae_v5_event_too_large")
    }

    fn end_line(&mut self, out: &mut Vec<(String, String)>) -> Result<()> {
        let bytes = std::mem::take(&mut self.line);
        let line = std::str::from_utf8(&bytes)
            .map_err(|_| Error::http(502, "Trae v5 SSE 不是有效 UTF-8"))?;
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
            if self.bytes > self.current_event_limit() {
                return Err(Self::event_too_large());
            }
        } else if let Some(d) = line.strip_prefix("data:") {
            if !self.data.is_empty() {
                self.data.push('\n');
            }
            self.data.push_str(d.strip_prefix(' ').unwrap_or(d));
        }
        Ok(())
    }

    pub fn push(&mut self, mut input: &[u8]) -> Result<Vec<(String, String)>> {
        let mut frames = Vec::new();
        while !input.is_empty() {
            if self.skip_lf {
                self.skip_lf = false;
                if input[0] == b'\n' {
                    input = &input[1..];
                    continue;
                }
            }
            let limit = self.current_event_limit();
            match input.iter().position(|&b| b == b'\r' || b == b'\n') {
                Some(pos) => {
                    let sep = input[pos];
                    self.bytes = self.bytes.saturating_add(pos + 1);
                    if self.bytes > limit {
                        return Err(Self::event_too_large());
                    }
                    self.line.extend_from_slice(&input[..pos]);
                    self.end_line(&mut frames)?;
                    self.skip_lf = sep == b'\r';
                    input = &input[pos + 1..];
                }
                None => {
                    self.bytes = self.bytes.saturating_add(input.len());
                    if self.bytes > limit {
                        return Err(Self::event_too_large());
                    }
                    self.line.extend_from_slice(input);
                    break;
                }
            }
        }
        Ok(frames)
    }

    pub fn finish(&mut self) -> Result<Vec<(String, String)>> {
        let mut frames = Vec::new();
        if !self.line.is_empty() {
            self.end_line(&mut frames)?;
        }
        self.end_line(&mut frames)?;
        Ok(frames)
    }
}

pub(crate) const TOOL_SLOT_PREFIX: &str = "__trae_client_tool_slot_";

fn norm_name(s: &str) -> String {
    s.chars()
        .filter(|ch| ch.is_ascii_alphanumeric())
        .map(|ch| ch.to_ascii_lowercase())
        .collect()
}

pub(crate) fn is_tool_search_name(name: &str) -> bool {
    norm_name(name) == "toolsearch"
}

pub(crate) fn is_defer_execute_name(name: &str) -> bool {
    norm_name(name) == "deferexecutetool"
}

pub(crate) fn tool_slot_name(idx: usize) -> String {
    format!("{TOOL_SLOT_PREFIX}{idx}")
}

/// 循环剥离 `mcp__<server>__`、`client.`、`client_` 前缀，返回去前缀后的工具名。
pub(crate) fn strip_slot_prefixes(name: &str) -> &str {
    let mut s = name.trim();
    loop {
        let lower = s.to_ascii_lowercase();
        if lower.starts_with("mcp__") {
            if let Some(rel) = s[5..].find("__").filter(|&r| r > 0) {
                s = &s[5 + rel + 2..];
                continue;
            }
        }
        if lower.starts_with("client.") || lower.starts_with("client_") {
            s = &s[7..];
            continue;
        }
        break;
    }
    s
}

/// 严格识别网关最小工具数占位槽：支持 `__trae_client_tool_slot_<digits>` 与历史 `tool_slot_<digits>`，
/// 自动剥离嵌套 `mcp__...__` / `client.` / `client_` 前缀并大小写不敏感匹配。
pub(crate) fn is_tool_slot_name(name: &str) -> bool {
    let lower = strip_slot_prefixes(name).to_ascii_lowercase();
    let digits = lower
        .strip_prefix(TOOL_SLOT_PREFIX)
        .or_else(|| lower.strip_prefix("tool_slot_"));
    digits.is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()))
}

pub fn resolve_declared<'a>(
    offered: &'a [OfferedTool],
    raw: &str,
    loose: bool,
) -> Option<&'a OfferedTool> {
    let key = raw.trim();
    if key.is_empty() {
        return None;
    }
    if let Some(exact) = offered.iter().find(|t| t.name == key) {
        return Some(exact);
    }
    if let Some(ci) = offered.iter().find(|t| t.name.eq_ignore_ascii_case(key)) {
        return Some(ci);
    }
    let normalized = norm_name(key);
    if !normalized.is_empty() {
        if let Some(hit) = offered.iter().find(|t| norm_name(&t.name) == normalized) {
            return Some(hit);
        }
        if loose && normalized.len() >= 2 {
            let near: Vec<&OfferedTool> = offered
                .iter()
                .filter(|t| {
                    let tn = norm_name(&t.name);
                    tn.contains(&normalized) || normalized.contains(&tn)
                })
                .collect();
            if near.len() == 1 {
                return Some(near[0]);
            }
        }
    }
    None
}

pub fn tool_search_text(names: &[String], offered: &[OfferedTool]) -> String {
    let mut items = Vec::new();
    let mut seen = HashSet::new();
    for raw in names {
        let Some(tool) = resolve_declared(offered, raw, true) else {
            continue;
        };
        if !seen.insert(tool.name.as_str()) {
            continue;
        }
        let schema = match &tool.parameters {
            Value::String(s) => s.clone(),
            other => serde_json::to_string_pretty(other).unwrap_or_else(|_| "{}".into()),
        };
        items.push(format!(
            "## {}\n{}\n\nParameters:\n```json\n{}\n```",
            tool.name, tool.description, schema
        ));
    }
    if items.is_empty() {
        for tool in offered.iter().take(40) {
            let schema = match &tool.parameters {
                Value::String(s) => s.clone(),
                other => serde_json::to_string_pretty(other).unwrap_or_else(|_| "{}".into()),
            };
            items.push(format!(
                "## {}\n{}\n\nParameters:\n```json\n{}\n```",
                tool.name, tool.description, schema
            ));
        }
    }
    if items.is_empty() {
        return "No tools are available to this client.".into();
    }
    format!(
        "Found {} tool(s). Use DeferExecuteTool to invoke them.\n\n{}",
        items.len(),
        items.join("\n\n")
    )
}

pub fn extract_search_names(args: &Value) -> Vec<String> {
    let mut out = Vec::new();
    for key in ["tool_names", "names"] {
        match args.get(key) {
            Some(Value::Array(arr)) => {
                for item in arr {
                    if let Some(s) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                        out.push(s.to_string());
                    }
                }
                if !out.is_empty() {
                    return out;
                }
            }
            Some(Value::String(raw)) => {
                let trimmed = raw.trim();
                if !trimmed.is_empty() {
                    match serde_json::from_str::<Value>(trimmed) {
                        Ok(Value::Array(arr)) => {
                            for item in arr {
                                if let Some(s) =
                                    item.as_str().map(str::trim).filter(|s| !s.is_empty())
                                {
                                    out.push(s.to_string());
                                }
                            }
                        }
                        Ok(Value::String(s)) => {
                            let s = s.trim();
                            if !s.is_empty() {
                                out.push(s.to_string());
                            }
                        }
                        Ok(_) => {}
                        Err(_) => {
                            out.push(trimmed.to_string());
                        }
                    }
                    if !out.is_empty() {
                        return out;
                    }
                }
            }
            _ => {}
        }
    }
    for key in ["tool_name", "query"] {
        if let Some(s) = args
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            out.push(s.to_string());
            break;
        }
    }
    out
}

/// 递归深合并单个 JSON 槽位：支持字符串前缀快照/后缀拼接（空串占位保留原值）、
/// 嵌套对象深合并，以及数组按下标逐元素合并（对齐 solo_agent 工具参数分片格式）。
fn merge_v5_slot(dst: &mut Value, src: Value) {
    match (dst, src) {
        (Value::String(cur), Value::String(s)) => {
            if s.is_empty() {
                // 上游对已完成槽位发送空串 "" 作为占位，保留已有内容。
            } else if cur.is_empty() || s.starts_with(cur.as_str()) {
                *cur = s;
            } else {
                cur.push_str(&s);
            }
        }
        (Value::Object(dst_obj), Value::Object(src_obj)) => {
            merge_v5_value(dst_obj, src_obj);
        }
        (Value::Array(dst_arr), Value::Array(src_arr)) => {
            for (idx, item) in src_arr.into_iter().enumerate() {
                if idx < dst_arr.len() {
                    merge_v5_slot(&mut dst_arr[idx], item);
                } else {
                    dst_arr.push(item);
                }
            }
        }
        (slot, other) => {
            *slot = other;
        }
    }
}

/// 递归深合并 v5 工具参数片段：支持嵌套对象与数组跨多个 delta 分片拼接。
fn merge_v5_value(
    dst: &mut serde_json::Map<String, Value>,
    src: serde_json::Map<String, Value>,
) {
    for (k, v) in src {
        if let Some(existing) = dst.get_mut(&k) {
            merge_v5_slot(existing, v);
        } else {
            dst.insert(k, v);
        }
    }
}

pub fn merge_v5_args(pieces: &[String]) -> Value {
    if pieces.is_empty() {
        return json!({});
    }
    let joined = pieces.concat();
    if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(&joined) {
        return Value::Object(map);
    }
    let mut out = serde_json::Map::new();
    for piece in pieces {
        if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(piece) {
            merge_v5_value(&mut out, map);
        }
    }
    Value::Object(out)
}

#[derive(Default)]
pub struct UsageAgg {
    prompt: i64,
    completion: i64,
    reasoning: i64,
    cache_read: i64,
    cache_write: i64,
    has_data: bool,
    seen_cache_field: bool,
}

impl UsageAgg {
    pub fn add_round(&mut self, raw: &Value) {
        let p = util::integer(&raw["prompt_tokens"]).unwrap_or(0).max(0);
        let c = util::integer(&raw["completion_tokens"]).unwrap_or(0).max(0);
        if p == 0 && c == 0 {
            return;
        }
        let r = raw
            .pointer("/completion_tokens_details/reasoning_tokens")
            .or_else(|| raw.get("reasoning_tokens"))
            .and_then(util::integer)
            .unwrap_or(0)
            .max(0);
        let cr = [
            raw.pointer("/prompt_tokens_details/cached_tokens"),
            raw.get("cache_read_input_tokens"),
            raw.get("cached_tokens"),
        ]
        .into_iter()
        .flatten()
        .filter_map(util::integer)
        .filter(|n| *n >= 0)
        .max();
        let cw = raw
            .get("cache_creation_input_tokens")
            .and_then(util::integer)
            .filter(|n| *n >= 0);
        if cr.is_some() || cw.is_some() {
            self.seen_cache_field = true;
        }
        if !self.has_data {
            self.prompt = p;
            self.completion = c;
            self.reasoning = r;
            self.cache_read = cr.unwrap_or(0).min(p);
            self.cache_write = cw.unwrap_or(0).min(p);
            self.has_data = true;
        } else {
            self.prompt = self.prompt.saturating_add(p);
            self.completion = self.completion.saturating_add(c);
            self.reasoning = self.reasoning.saturating_add(r);
            self.cache_read = self
                .cache_read
                .saturating_add(cr.unwrap_or(0))
                .min(self.prompt);
            self.cache_write = self
                .cache_write
                .saturating_add(cw.unwrap_or(0))
                .min(self.prompt);
        }
    }

    pub fn to_usage_value(&self) -> Option<Value> {
        if !self.has_data {
            return None;
        }
        let mut raw = json!({
            "prompt_tokens": self.prompt,
            "completion_tokens": self.completion,
            "total_tokens": self.prompt.saturating_add(self.completion),
        });
        if self.seen_cache_field {
            raw["cache_read_input_tokens"] = json!(self.cache_read);
            raw["cache_creation_input_tokens"] = json!(self.cache_write);
        }
        if self.reasoning > 0 {
            raw["reasoning_tokens"] = json!(self.reasoning);
        }
        normalize_usage(&raw)
    }
}

pub fn map_v5_finish(raw: &str) -> &'static str {
    match raw.trim().to_ascii_lowercase().as_str() {
        "tool_calls" | "tool_use" => "tool_calls",
        "length" | "max_tokens" | "max_output_tokens" | "max_length" => "length",
        "content_filter" | "safety" | "sensitive" => "content_filter",
        _ => "stop",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deep_merges_nested_defer_execute_tool_deltas() {
        let pieces = vec![
            r#"{"params":"","toolName":"bash"}"#.to_string(),
            r#"{"params":{"command":"python3 - <<'EOF"}}"#.to_string(),
            r#"{"params":{"command":"'\nfor i in range(1,"}}"#.to_string(),
            r#"{"params":{"command":" 6):\n    print(i)\nEOF"}}"#.to_string(),
        ];
        let merged = merge_v5_args(&pieces);
        assert_eq!(merged["toolName"], json!("bash"));
        assert_eq!(
            merged["params"]["command"],
            json!("python3 - <<'EOF'\nfor i in range(1, 6):\n    print(i)\nEOF")
        );
    }

    #[test]
    fn merges_streamed_array_patches_without_clobbering_completed_prefix_slots() {
        let p1 = vec![
            r#"{"tool_names":["set_constraints"]}"#.to_string(),
            r#"{"tool_names":["","add_task_scope","set_goals"]}"#.to_string(),
        ];
        assert_eq!(
            merge_v5_args(&p1)["tool_names"],
            json!(["set_constraints", "add_task_scope", "set_goals"])
        );

        let p2 = vec![
            r#"{"tool_names":["Bash","add"]}"#.to_string(),
            r#"{"tool_names":["","_intent"]}"#.to_string(),
        ];
        assert_eq!(
            merge_v5_args(&p2)["tool_names"],
            json!(["Bash", "add_intent"])
        );
    }

    #[test]
    fn decoder_allows_large_history_frames_and_caps_regular_events_with_code() {
        let big = "x".repeat(1_600_000);
        let history_frame = format!("event: history\ndata: {{\"payload\":\"{big}\"}}\n\n");
        let mut dec = V5SseDecoder::default();
        let frames = dec.push(history_frame.as_bytes()).expect("1.6MiB history 帧应放行");
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].0, "history");
        assert!(frames[0].1.len() > 1_600_000);

        let delta_frame = format!("event: output_text_delta\ndata: {{\"delta\":\"{big}\"}}\n\n");
        let mut dec2 = V5SseDecoder::default();
        let err = dec2
            .push(delta_frame.as_bytes())
            .expect_err("普通增量帧超 1MiB 应拦截");
        assert_eq!(err.status, Some(502));
        assert_eq!(err.code.as_deref(), Some("trae_v5_event_too_large"));
    }

    #[test]
    fn usage_agg_accumulates_prompt_and_cache_across_rounds() {
        let mut agg = UsageAgg::default();
        agg.add_round(&json!({
            "prompt_tokens": 3370,
            "completion_tokens": 45,
            "cache_read_input_tokens": 2000
        }));
        agg.add_round(&json!({
            "prompt_tokens": 3545,
            "completion_tokens": 60,
            "cache_read_input_tokens": 3504
        }));
        let out = agg.to_usage_value().unwrap();
        assert_eq!(out["prompt_tokens"], json!(6915));
        assert_eq!(out["completion_tokens"], json!(105));
        assert_eq!(out["total_tokens"], json!(7020));
        assert_eq!(out["cache_read_input_tokens"], json!(5504));
    }

    #[test]
    fn extracts_search_names_from_json_string_arrays_and_single_strings() {
        assert_eq!(
            extract_search_names(&json!({ "tool_names": "[\"exec_command\", \"read_file\"]" })),
            vec!["exec_command", "read_file"]
        );
        assert_eq!(
            extract_search_names(&json!({ "names": "[\"bash\"]" })),
            vec!["bash"]
        );
        assert_eq!(
            extract_search_names(&json!({ "tool_names": "exec_command" })),
            vec!["exec_command"]
        );
        assert_eq!(
            extract_search_names(&json!({ "tool_names": "[]" })),
            Vec::<String>::new()
        );
        assert_eq!(
            extract_search_names(&json!({ "tool_names": "[]", "query": "grep" })),
            vec!["grep"]
        );
    }

    #[test]
    fn recognizes_meta_tools_and_placeholder_slots_with_nested_prefixes() {
        for name in ["ToolSearch", "tool_search", "tool-search", "TOOL_SEARCH"] {
            assert!(is_tool_search_name(name));
            assert!(!is_defer_execute_name(name));
        }
        for name in [
            "DeferExecuteTool",
            "defer_execute_tool",
            "defer-execute-tool",
            "DEFER_EXECUTE_TOOL",
        ] {
            assert!(is_defer_execute_name(name));
            assert!(!is_tool_search_name(name));
        }
        assert_eq!(tool_slot_name(0), "__trae_client_tool_slot_0");
        assert_eq!(tool_slot_name(13), "__trae_client_tool_slot_13");

        for slot in [
            "__trae_client_tool_slot_0",
            "__TRAE_CLIENT_TOOL_SLOT_15",
            "client___trae_client_tool_slot_3",
            "client.__trae_client_tool_slot_4",
            "mcp__client____trae_client_tool_slot_5",
            "mcp__srv__client_tool_slot_01",
            "tool_slot_01",
            "  client.tool_slot_16  ",
        ] {
            assert!(is_tool_slot_name(slot), "{slot} should match placeholder slot");
        }
        for non_slot in [
            "__trae_client_tool_slot_",
            "__trae_client_tool_slot_1a",
            "tool_slot_",
            "tool_slot_foo",
            "my_tool_slot_1",
            "read_file",
            "ToolSearch",
        ] {
            assert!(!is_tool_slot_name(non_slot), "{non_slot} must not match placeholder slot");
        }
    }
}
