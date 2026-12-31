//! OpenAI 消息/工具规范化，移植当前 Qoder 原生规则，不运行任何工具。
//! 用户图片保留 image_url；显式失败的助手轮次连同对应工具结果一起移除。
use super::util;
use agent2api_wasm_sdk::{json, Error, Result, Value};
use sha2::{Digest, Sha256};
use std::collections::HashSet;

const UNCACHED_TYPES: &[&str] = &["thinking", "redacted_thinking", "tool_use", "tool_result"];

pub struct Normalized {
    pub messages: Vec<Value>,
    pub system: Value,
}

pub fn text(content: &Value) -> String {
    match content {
        Value::String(text) => text.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter_map(|part| {
                part.as_str()
                    .or_else(|| part["text"].as_str())
                    .or_else(|| part["content"].as_str())
            })
            .collect(),
        _ => String::new(),
    }
}

fn call_id(msg_idx: usize, call_idx: usize, name: &str, arguments: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(msg_idx.to_string().as_bytes());
    hasher.update([0]);
    hasher.update(call_idx.to_string().as_bytes());
    hasher.update([0]);
    hasher.update(name.as_bytes());
    hasher.update([0]);
    hasher.update(arguments.as_bytes());
    let hex = format!("{:x}", hasher.finalize());
    format!("call_{}", &hex[..32])
}

fn valid_tool_call_id(value: &str) -> bool {
    !value.is_empty() && value.len() <= 512 && !value.contains('\0')
}

fn user_blocks(content: &Value) -> Result<Vec<Value>> {
    let mut parts = Vec::new();
    match content {
        Value::String(text) => {
            if !text.is_empty() {
                parts.push(json!({ "type": "text", "text": text }));
            }
        }
        Value::Array(items) => {
            for part in items {
                if let Some(text) = part.as_str() {
                    if !text.is_empty() {
                        parts.push(json!({ "type": "text", "text": text }));
                    }
                    continue;
                }
                let part_type = part["type"].as_str().unwrap_or("");
                if part_type == "image_url" {
                    let url = part["image_url"]
                        .as_str()
                        .or_else(|| part["image_url"]["url"].as_str())
                        .ok_or_else(|| Error::http(400, "Qoder 图片地址格式无效"))?;
                    if url.is_empty()
                        || url.chars().any(char::is_control)
                        || !(url.starts_with("data:image/")
                            || url.starts_with("https://")
                            || url.starts_with("http://"))
                    {
                        return Err(Error::http(
                            400,
                            "Qoder 只接受图片 data URL 或 HTTP 图片地址",
                        ));
                    }
                    parts.push(json!({ "type": "image_url", "image_url": part["image_url"] }));
                } else if part_type.is_empty() || part_type == "text" {
                    if let Some(text) = part["text"]
                        .as_str()
                        .or_else(|| part["content"].as_str())
                        .filter(|value| !value.is_empty())
                    {
                        parts.push(json!({ "type": "text", "text": text }));
                    }
                } else if let Some(object) = part.as_object() {
                    let mut cleaned = object.clone();
                    cleaned.remove("cache_control");
                    parts.push(Value::Object(cleaned));
                }
            }
        }
        _ => {}
    }
    Ok(parts)
}

fn mark_last_user_cache(messages: &mut [Value]) {
    let Some(last) = messages.last_mut() else {
        return;
    };
    if last["role"] != "user" {
        return;
    }
    let Some(blocks) = last["content"].as_array_mut() else {
        return;
    };
    let Some(at) = blocks.iter().rposition(|block| {
        block["type"]
            .as_str()
            .is_some_and(|kind| !kind.is_empty() && !UNCACHED_TYPES.contains(&kind))
    }) else {
        return;
    };
    blocks[at]["cache_control"] = json!({ "type": "ephemeral" });
    let mirrored = Value::Array(blocks.clone());
    last["contents"] = mirrored;
}

pub fn normalize(body: &Value) -> Result<Normalized> {
    let raw = body["messages"]
        .as_array()
        .filter(|rows| !rows.is_empty())
        .ok_or_else(|| Error::http(400, "Qoder 请求缺少有效消息数组"))?;
    let mut in_leading_system = true;
    let mut leading_system = Vec::new();
    let mut messages = Vec::new();
    let mut dropped = Vec::new();
    let mut open_calls: Vec<String> = Vec::new();
    let mut kept_calls: HashSet<String> = HashSet::new();
    for (msg_idx, row) in raw.iter().enumerate() {
        let role = row["role"]
            .as_str()
            .ok_or_else(|| Error::http(400, "Qoder 消息角色无效"))?;
        if role == "assistant"
            && (util::truthy(&row["__failed"]) || util::truthy(&row["__aborted"]))
        {
            in_leading_system = false;
            open_calls.clear();
            kept_calls.clear();
            dropped.extend(
                row["tool_calls"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|call| call["id"].as_str())
                    .map(str::to_string),
            );
            continue;
        }
        if role == "tool" && dropped.iter().any(|id| row["tool_call_id"] == *id) {
            in_leading_system = false;
            continue;
        }
        match role {
            "system" | "developer" => {
                let content = neutralize_system_openers(&text(&row["content"]));
                if !content.is_empty() {
                    if in_leading_system {
                        leading_system.push(json!({ "type": "text", "text": content }));
                    } else {
                        messages.push(json!({
                            "role": "system",
                            "content": [{ "type": "text", "text": content }],
                        }));
                    }
                }
            }
            "user" => {
                in_leading_system = false;
                open_calls.clear();
                kept_calls.clear();
                let parts = user_blocks(&row["content"])?;
                messages.push(json!({ "role": "user", "content": parts.clone(), "contents": parts }));
            }
            "assistant" => {
                in_leading_system = false;
                open_calls.clear();
                kept_calls.clear();
                let mut content = text(&row["content"]);
                let mut calls = Vec::new();
                for (call_idx, call) in row["tool_calls"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .enumerate()
                {
                    let name = call["function"]["name"]
                        .as_str()
                        .filter(|value| !value.is_empty())
                        .ok_or_else(|| Error::http(400, "Qoder 工具调用缺少名称"))?;
                    let arguments = match call["function"].get("arguments") {
                        Some(Value::String(value)) => value.clone(),
                        Some(value) => value.to_string(),
                        None => "{}".into(),
                    };
                    let id = call["id"]
                        .as_str()
                        .map(str::trim)
                        .filter(|value| !value.is_empty())
                        .map(str::to_string)
                        .unwrap_or_else(|| call_id(msg_idx, call_idx, name, &arguments));
                    open_calls.push(id.clone());
                    calls.push(json!({ "id": id, "type": "function", "function": { "name": name, "arguments": arguments } }));
                }
                if !open_calls.is_empty() {
                    for next in &raw[msg_idx + 1..] {
                        if next["role"] != "tool" {
                            break;
                        }
                        if let Some(id) = next["tool_call_id"]
                            .as_str()
                            .map(str::trim)
                            .filter(|value| !value.is_empty())
                        {
                            if open_calls.iter().any(|open| open == id) {
                                kept_calls.insert(id.to_string());
                            }
                        }
                    }
                }
                if content.is_empty() && !calls.is_empty() {
                    content.push(' ');
                }
                let mut message = json!({ "role": "assistant", "content": content });
                if let Some(reasoning) = row
                    .get("reasoning_content")
                    .filter(|value| value.is_string())
                {
                    message["reasoning_content"] = reasoning.clone();
                }
                if !calls.is_empty() {
                    message["tool_calls"] = json!(calls);
                }
                messages.push(message);
            }
            "tool" => {
                in_leading_system = false;
                let named = row["tool_call_id"].as_str().map(str::trim).unwrap_or("");
                let id = if !named.is_empty() {
                    if !valid_tool_call_id(named) {
                        return Err(Error::http(400, "Qoder 工具结果缺少有效调用标识"));
                    }
                    if let Some(pos) = open_calls.iter().position(|open| open == named) {
                        open_calls.remove(pos)
                    } else if let Some(pos) =
                        open_calls.iter().position(|open| !kept_calls.contains(open))
                    {
                        open_calls.remove(pos)
                    } else {
                        named.to_string()
                    }
                } else {
                    let pos = open_calls
                        .iter()
                        .position(|open| !kept_calls.contains(open))
                        .ok_or_else(|| Error::http(400, "Qoder 工具结果缺少有效调用标识"))?;
                    open_calls.remove(pos)
                };
                messages.push(
                    json!({ "role": "tool", "tool_call_id": id, "content": text(&row["content"]) }),
                );
            }
            _ => return Err(Error::http(400, "Qoder 不支持当前消息角色，未静默丢弃消息")),
        }
    }
    let (system, mut out) = if leading_system.is_empty() {
        (json!([]), messages)
    } else {
        let system = Value::Array(leading_system.clone());
        let mut out = Vec::with_capacity(messages.len() + 1);
        out.push(json!({ "role": "system", "content": leading_system }));
        out.extend(messages);
        (system, out)
    };
    mark_last_user_cache(&mut out);
    Ok(Normalized {
        messages: out,
        system,
    })
}
pub fn tools(body: &Value) -> Result<Vec<Value>> {
    let Some(value) = body.get("tools").filter(|value| !value.is_null()) else {
        return Ok(Vec::new());
    };
    let tools = value
        .as_array()
        .ok_or_else(|| Error::http(400, "Qoder tools 必须是数组"))?;
    let mut output = Vec::new();
    for tool in tools {
        let function = tool["function"]
            .as_object()
            .filter(|function| {
                function
                    .get("name")
                    .and_then(Value::as_str)
                    .is_some_and(|name| !name.is_empty())
            })
            .ok_or_else(|| Error::http(400, "Qoder 只支持有效的函数工具定义"))?;
        let mut mapped = json!({ "name": function.get("name") });
        for key in ["description", "parameters", "strict"] {
            if let Some(value) = function.get(key) {
                mapped[key] = value.clone();
            }
        }
        output.push(json!({ "type": "function", "function": mapped }));
    }
    Ok(output)
}

const AGENT_SDK_LINE: &str = "You are a Claude agent, built on Anthropic's Claude Agent SDK.";

/// 仅对 system/developer 中的第三方客户端固定开场句做最小改写，避免触发 Qoder 上游假排队（10605/p3）或 400。
/// 不改动 user/assistant/tool 消息，其余系统提示词逐字保留。
pub fn neutralize_system_openers(text: &str) -> String {
    let mut out = replace_ascii_ci(
        text,
        "you are claude code, anthropic's official cli for claude, running within the claude agent sdk.",
        AGENT_SDK_LINE,
    );
    out = replace_ascii_ci(
        &out,
        "you are claude code, anthropic's official cli for claude.",
        AGENT_SDK_LINE,
    );
    out = replace_ascii_ci(
        &out,
        "you are claude code, anthropic's official cli tool for claude.",
        AGENT_SDK_LINE,
    );
    out = replace_ascii_ci(
        &out,
        "you are zcode, an interactive agent",
        "You are an interactive coding agent",
    );
    out = replace_ascii_ci(&out, "you are kimi code,", "You are a coding agent,");
    out = replace_ascii_ci(
        &out,
        "you are codex, based on",
        "You are a coding agent, based on",
    );
    insert_harness_comma(&out)
}

fn replace_ascii_ci(input: &str, needle_lower: &str, replacement: &str) -> String {
    let lower = input.to_ascii_lowercase();
    if !lower.contains(needle_lower) {
        return input.to_string();
    }
    let mut result = String::with_capacity(input.len());
    let mut pos = 0;
    while let Some(rel) = lower[pos..].find(needle_lower) {
        let start = pos + rel;
        let end = start + needle_lower.len();
        result.push_str(&input[pos..start]);
        result.push_str(replacement);
        pos = end;
    }
    result.push_str(&input[pos..]);
    result
}

fn is_word_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

fn insert_harness_comma(input: &str) -> String {
    const CONNECTORS: [&str; 5] = [
        "powered by",
        "running on",
        "running in",
        "built on",
        "based on",
    ];
    let lower = input.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let mut result = String::with_capacity(input.len() + 8);
    let mut cursor = 0;
    let mut search = 0;
    while let Some(rel) = lower[search..].find("you are ") {
        let start = search + rel;
        if start > 0 && is_word_byte(bytes[start - 1]) {
            search = start + 8;
            continue;
        }
        let after_prefix = start + 8;
        let article_end = ["an ", "a ", "the "]
            .iter()
            .find_map(|article| {
                lower[after_prefix..]
                    .starts_with(article)
                    .then_some(after_prefix + article.len())
            });
        let Some(scan_start) = article_end else {
            search = after_prefix;
            continue;
        };
        let mut inserted = false;
        let mut idx = scan_start;
        while idx < bytes.len() && idx.saturating_sub(scan_start) <= 80 {
            if matches!(bytes[idx], b'\n' | b'\r' | b'.' | b',') {
                break;
            }
            let role_len = if lower[idx..].starts_with("agent") {
                Some(5)
            } else if lower[idx..].starts_with("assistant") {
                Some(9)
            } else {
                None
            };
            if let Some(len) = role_len {
                let before_ok = idx == 0 || !is_word_byte(bytes[idx - 1]);
                let after_role = idx + len;
                let after_ok = after_role < bytes.len() && bytes[after_role].is_ascii_whitespace();
                if before_ok && after_ok {
                    let mut conn_start = after_role;
                    while conn_start < bytes.len()
                        && matches!(bytes[conn_start], b' ' | b'\t')
                    {
                        conn_start += 1;
                    }
                    let matched = CONNECTORS.iter().find(|conn| {
                        lower[conn_start..].starts_with(*conn)
                            && bytes
                                .get(conn_start + conn.len())
                                .is_none_or(|b| !is_word_byte(*b))
                    });
                    if matched.is_some() {
                        result.push_str(&input[cursor..after_role]);
                        result.push_str(", ");
                        cursor = conn_start;
                        search = conn_start;
                        inserted = true;
                        break;
                    }
                }
            }
            idx += 1;
            while idx < bytes.len() && !input.is_char_boundary(idx) {
                idx += 1;
            }
        }
        if !inserted {
            search = after_prefix;
        }
    }
    result.push_str(&input[cursor..]);
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rewrites_known_qoder_trapped_openers_only() {
        assert_eq!(
            neutralize_system_openers("You are an AI agent powered by DeepSeek Harness."),
            "You are an AI agent, powered by DeepSeek Harness."
        );
        assert_eq!(
            neutralize_system_openers("You are Claude Code, Anthropic's official CLI for Claude."),
            AGENT_SDK_LINE
        );
        assert_eq!(
            neutralize_system_openers(
                "You are Claude Code, Anthropic's official CLI for Claude, running within the Claude Agent SDK."
            ),
            AGENT_SDK_LINE
        );
        assert_eq!(
            neutralize_system_openers("You are ZCode, an interactive agent working on code."),
            "You are an interactive coding agent working on code."
        );
        assert_eq!(
            neutralize_system_openers(
                "You are Kimi Code, an interactive general AI agent running on a user's computer."
            ),
            "You are a coding agent, an interactive general AI agent running on a user's computer."
        );
        assert_eq!(
            neutralize_system_openers("You are Codex, based on GPT-5."),
            "You are a coding agent, based on GPT-5."
        );
        assert_eq!(
            neutralize_system_openers("You are a helpful assistant."),
            "You are a helpful assistant."
        );
    }

    #[test]
    fn user_blocks_mirror_contents_and_mark_only_last_user_cacheable_block() {
        let body = json!({
            "messages": [
                { "role": "system", "content": "You are Codex." },
                { "role": "user", "content": [{ "type": "text", "text": "review this diff", "cache_control": { "type": "ephemeral" } }] },
                { "role": "assistant", "content": "", "tool_calls": [{ "type": "function", "function": { "name": "shell", "arguments": "{\"cmd\":\"git diff\"}" } }] },
                { "role": "tool", "content": "diff --git a/x b/x" },
                { "role": "assistant", "content": "Looks fine. Anything else?" },
                { "role": "user", "content": [
                    { "type": "text", "text": "check the tests" },
                    { "type": "thinking", "thinking": "skip me" }
                ] }
            ]
        });
        let normalized = normalize(&body).expect("normalize ok");
        assert_eq!(normalized.system, json!([{ "type": "text", "text": "You are Codex." }]));
        assert_eq!(normalized.messages[0]["role"], "system");
        assert_eq!(normalized.messages[0]["content"], normalized.system);
        for row in normalized.messages.iter().filter(|row| row["role"] == "user") {
            assert!(row["content"].is_array());
            assert_eq!(row["contents"], row["content"]);
        }
        assert!(normalized.messages[1]["content"][0].get("cache_control").is_none());
        let last = normalized.messages.last().unwrap();
        assert_eq!(last["role"], "user");
        assert_eq!(last["content"][0]["cache_control"], json!({ "type": "ephemeral" }));
        assert!(last["content"][1].get("cache_control").is_none());
        assert_eq!(last["contents"], last["content"]);
        assert_eq!(text(&last["content"]), "check the tests");
    }

    #[test]
    fn tool_tail_has_no_cache_control_and_mid_system_stays_in_place() {
        let body = json!({
            "messages": [
                { "role": "system", "content": "lead" },
                { "role": "developer", "content": "dev" },
                { "role": "user", "content": "step 1" },
                { "role": "system", "content": "mid note" },
                { "role": "assistant", "content": "", "tool_calls": [{ "type": "function", "function": { "name": "bash", "arguments": "{}" } }] },
                { "role": "tool", "content": "ok" }
            ]
        });
        let normalized = normalize(&body).expect("normalize ok");
        assert_eq!(
            normalized.system,
            json!([
                { "type": "text", "text": "lead" },
                { "type": "text", "text": "dev" }
            ])
        );
        assert_eq!(normalized.messages[0]["role"], "system");
        assert_eq!(normalized.messages[0]["content"], normalized.system);
        assert_eq!(normalized.messages[1]["role"], "user");
        assert_eq!(normalized.messages[1]["content"], json!([{ "type": "text", "text": "step 1" }]));
        assert_eq!(normalized.messages[2]["role"], "system");
        assert_eq!(normalized.messages[2]["content"], json!([{ "type": "text", "text": "mid note" }]));
        assert_eq!(normalized.messages.last().unwrap()["role"], "tool");
        for row in &normalized.messages {
            if let Some(parts) = row["content"].as_array() {
                for part in parts {
                    assert!(part.get("cache_control").is_none());
                }
            }
        }
    }

    #[test]
    fn missing_tool_call_ids_are_deterministic_and_distinct() {
        let twin = json!({ "type": "function", "function": { "name": "shell", "arguments": "{}" } });
        let body = json!({
            "messages": [
                { "role": "user", "content": "x" },
                { "role": "assistant", "content": "", "tool_calls": [twin.clone(), twin] },
                { "role": "tool", "content": "r1" },
                { "role": "tool", "content": "r2" }
            ]
        });
        let first = normalize(&body).expect("first ok");
        let second = normalize(&body).expect("second ok");
        let id0 = first.messages[1]["tool_calls"][0]["id"].as_str().unwrap();
        let id1 = first.messages[1]["tool_calls"][1]["id"].as_str().unwrap();
        assert!(id0.starts_with("call_") && id0.len() == 37);
        assert!(id1.starts_with("call_") && id1.len() == 37);
        assert_ne!(id0, id1);
        assert_eq!(id0, second.messages[1]["tool_calls"][0]["id"].as_str().unwrap());
        assert_eq!(first.messages[2]["tool_call_id"], id0);
        assert_eq!(first.messages[3]["tool_call_id"], id1);
        assert_eq!(first.system, json!([]));
    }
}
