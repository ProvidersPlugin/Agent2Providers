//! Trae CN v5 流式辅助工具：SSE 帧解码、工具名解析、`ToolSearch` 文本构造、
//! 嵌套参数分片深合并与多步用量累计。

use std::collections::HashSet;

use agent2api_wasm_sdk::{json, Error, Result, Value};

use super::{agent_v3_tools::OfferedTool, stream::normalize_usage, util};

const MAX_EVENT_BYTES: usize = 1024 * 1024;

#[derive(Default)]
pub struct V5SseDecoder {
    line: Vec<u8>,
    event: String,
    data: String,
    skip_lf: bool,
    bytes: usize,
}

impl V5SseDecoder {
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
        } else if let Some(d) = line.strip_prefix("data:") {
            if !self.data.is_empty() {
                self.data.push('\n');
            }
            self.data.push_str(d.strip_prefix(' ').unwrap_or(d));
        }
        Ok(())
    }

    pub fn push(&mut self, input: &[u8]) -> Result<Vec<(String, String)>> {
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
                return Err(Error::http(502, "Trae v5 单个流式事件超过大小限制"));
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

    pub fn finish(&mut self) -> Result<Vec<(String, String)>> {
        let mut frames = Vec::new();
        if !self.line.is_empty() {
            self.end_line(&mut frames)?;
        }
        self.end_line(&mut frames)?;
        Ok(frames)
    }
}

fn norm_name(s: &str) -> String {
    s.chars()
        .filter(|ch| ch.is_ascii_alphanumeric())
        .map(|ch| ch.to_ascii_lowercase())
        .collect()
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
        if let Some(arr) = args.get(key).and_then(Value::as_array) {
            for item in arr {
                if let Some(s) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                    out.push(s.to_string());
                }
            }
            if !out.is_empty() {
                return out;
            }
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

/// 递归深合并 v5 工具参数片段：支持嵌套对象（如 `{"params":{"command":"..."}}`）跨多个 delta 分片拼接。
fn merge_v5_value(
    dst: &mut serde_json::Map<String, Value>,
    src: serde_json::Map<String, Value>,
) {
    for (k, v) in src {
        match v {
            Value::String(s) => match dst.get_mut(&k) {
                Some(Value::String(cur)) if !cur.is_empty() => {
                    if s.starts_with(cur.as_str()) {
                        *cur = s;
                    } else {
                        cur.push_str(&s);
                    }
                }
                _ => {
                    dst.insert(k, Value::String(s));
                }
            },
            Value::Object(src_obj) => {
                let entry = dst
                    .entry(k)
                    .or_insert_with(|| Value::Object(serde_json::Map::new()));
                if !entry.is_object() {
                    *entry = Value::Object(serde_json::Map::new());
                }
                if let Value::Object(dst_obj) = entry {
                    merge_v5_value(dst_obj, src_obj);
                }
            }
            other => {
                dst.insert(k, other);
            }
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
            self.cache_read = cr.unwrap_or(0);
            self.cache_write = cw.unwrap_or(0);
            self.has_data = true;
        } else {
            self.completion = self.completion.saturating_add(c);
            self.reasoning = self.reasoning.saturating_add(r);
            self.cache_read = self.cache_read.max(cr.unwrap_or(0));
            self.cache_write = self.cache_write.max(cw.unwrap_or(0));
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
}
