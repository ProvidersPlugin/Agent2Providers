//! WorkBuddy 通道敏感指纹出站前改写与 11-128 两级自动重试兜底（兼容新旧宿主防重放约束）。
//!
//! 1. 出站前对所有消息角色执行最小改写（FLAGGED），覆盖 system / user / assistant 中的已知客户端指纹；
//! 2. 服务端仍返回 400 / 11128 unapproved channel 时，先尝试在 system / assistant 开场身份句插入逗号（comma_pause），
//!    再不行则将 system 提示词包入 <instructions> 移至首条 user 消息（system_as_user），并按系统提示摘要记住策略；
//! 3. 若旧版宿主因单次出口防重放拦截了调用内重试，则捕获 request_replay_blocked、记住升级策略供后续请求生效，
//!    并将原始上游 400 错误返回宿主，避免对外暴露 502 request_replay_blocked。

use super::{errors, util};
use agent2api_wasm_sdk::{
    json,
    state::{self, Scope},
    Error, Value,
};

pub const DEFAULT_SYSTEM: &str = "You are a helpful AI assistant.";
const PROMPT_MODES_KEY: &str = "unapproved-prompt-modes";
const MAX_CACHED_MODES: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PromptMode {
    Default,
    Comma,
    Moved,
}

impl PromptMode {
    fn as_str(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::Comma => "comma",
            Self::Moved => "moved",
        }
    }

    fn parse(raw: Option<&str>) -> Self {
        match raw {
            Some("comma") => Self::Comma,
            Some("moved") => Self::Moved,
            _ => Self::Default,
        }
    }
}

pub fn is_unapproved_channel(status: u16, body: &Value) -> bool {
    if status != 400 {
        return false;
    }
    let msg = errors::message(body).to_ascii_lowercase();
    if msg.contains("first message is not system prompt") {
        return false;
    }
    errors::code(body) == Some(11_128)
        || msg.contains("unapproved channel")
        || msg.contains("illegal api invocation")
}

/// 判断本次重试失败是否源于宿主的单次出口防重放拦截。
pub fn is_replay_blocked(error: &Error) -> bool {
    error.code.as_deref() == Some("request_replay_blocked")
}

/// 当 comma_pause 后的调用内重发被旧版宿主防重放拦截时，确定应写入缓存供下次请求生效的策略。
pub fn fallback_mode_after_comma(touched_system: bool) -> PromptMode {
    if touched_system {
        PromptMode::Comma
    } else {
        PromptMode::Moved
    }
}

/// 提取系统提示词摘要键；为空或本身已是默认占位句时返回 None。
pub fn system_key(body: &Value) -> Option<String> {
    let messages = body["messages"].as_array()?;
    let mut parts = Vec::new();
    for msg in messages {
        if msg["role"]
            .as_str()
            .is_some_and(|r| r.eq_ignore_ascii_case("system"))
        {
            let text = content_text(&msg["content"]);
            if !text.is_empty() {
                parts.push(text);
            }
        }
    }
    let joined = parts.join("\n");
    let trimmed = joined.trim();
    if trimmed.is_empty() || trimmed == DEFAULT_SYSTEM {
        return None;
    }
    Some(util::hash(trimmed))
}

pub fn load_mode(key: &str) -> PromptMode {
    let Ok(snap) = state::get(Scope::Account, PROMPT_MODES_KEY, 1) else {
        return PromptMode::Default;
    };
    if !snap.compatible {
        return PromptMode::Default;
    }
    PromptMode::parse(snap.value["entries"][key].as_str())
}

pub fn save_mode(key: &str, mode: PromptMode) {
    if mode == PromptMode::Default {
        return;
    }
    let Ok(snap) = state::get(Scope::Account, PROMPT_MODES_KEY, 1) else {
        return;
    };
    if !snap.compatible {
        return;
    }
    let mut entries = snap.value["entries"]
        .as_object()
        .cloned()
        .unwrap_or_default();
    let mut order: Vec<String> = snap.value["order"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|v| v.as_str().map(str::to_string))
        .filter(|k| k != key && entries.contains_key(k))
        .collect();
    entries.insert(key.to_string(), json!(mode.as_str()));
    order.push(key.to_string());
    while order.len() > MAX_CACHED_MODES {
        let oldest = order.remove(0);
        entries.remove(&oldest);
    }
    let _ = state::compare_exchange(
        Scope::Account,
        PROMPT_MODES_KEY,
        1,
        snap.revision,
        json!({ "entries": entries, "order": order }),
        0,
    );
}

fn content_text(content: &Value) -> String {
    match content {
        Value::String(text) => text.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter_map(|p| p["text"].as_str())
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// 对所有消息角色执行已知指纹最小改写，并移除被计费头清空的空 system 块。
pub fn unflag_messages(body: &mut Value) -> bool {
    let Some(messages) = body["messages"].as_array_mut() else {
        return false;
    };
    let mut changed = false;
    let mut idx = messages.len();
    while idx > 0 {
        idx -= 1;
        let is_system = messages[idx]["role"]
            .as_str()
            .is_some_and(|r| r.eq_ignore_ascii_case("system"));
        match messages[idx].get_mut("content") {
            Some(Value::String(text)) => {
                let next = unflag_text(text);
                if next == *text {
                    continue;
                }
                changed = true;
                if next.trim().is_empty() && is_system {
                    messages.remove(idx);
                } else {
                    *text = next;
                }
            }
            Some(Value::Array(parts)) => {
                let mut here = false;
                let mut next_parts = Vec::with_capacity(parts.len());
                for part in parts.iter() {
                    if let Some(text) = part["text"].as_str() {
                        let next = unflag_text(text);
                        if next != text {
                            here = true;
                            if !next.trim().is_empty() {
                                let mut cloned = part.clone();
                                cloned["text"] = json!(next);
                                next_parts.push(cloned);
                            }
                            continue;
                        }
                    }
                    next_parts.push(part.clone());
                }
                if here {
                    changed = true;
                    if next_parts.is_empty() && is_system {
                        messages.remove(idx);
                    } else {
                        *parts = next_parts;
                    }
                }
            }
            _ => {}
        }
    }
    changed
}

pub fn unflag_text(input: &str) -> String {
    let mut out = strip_billing_header_lines(input);
    // Claude Code 身份句（直引号与弯引号）
    let cc_prefix = concat!("You are Claude Code, Anthropic", "'s official ", "CLI for Claude");
    let cc_curly = concat!("You are Claude Code, Anthropic\u{2019}s official ", "CLI for Claude");
    let cc_to = "You are Claude Code, Anthropic's CLI for Claude";
    out = replace_ascii_ci(&out, cc_prefix, cc_to);
    out = replace_ascii_ci(&out, cc_curly, cc_to);
    // Claude Code 首条 user 消息中的 Main branch 指纹
    let mb_from = concat!("Main ", "branch (you will usually use this for PRs)");
    out = replace_ascii_ci(&out, mb_from, "Main branch (usually the base for PRs)");
    // Codex CLI 开源声明指纹
    out = replace_codex_open_source(&out);
    // Codex CLI 身份句（含上游规则已替换为 Codex CLI tool 的变体；位于开头时补安全前缀）
    out = replace_codex_identity(&out);
    // DeepSeek Harness 身份句与 Web GUI 句
    out = replace_dsh_opener(&out);
    out = replace_dsh_web_gui(&out);
    out
}

fn strip_billing_header_lines(input: &str) -> String {
    let p1 = concat!("x-anthropic-billing-", "header:");
    let p2 = concat!("x-anthropic-billing-", "hdr:");
    let p3 = concat!("x\u{200b}-anthropic-billing-", "header:");
    let p4 = concat!("x\u{200b}-anthropic-billing-", "hdr:");
    let patterns = [p1, p2, p3, p4];
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while !rest.is_empty() {
        let lower = rest.to_ascii_lowercase();
        let found = patterns
            .iter()
            .filter_map(|pat| lower.find(pat).map(|pos| (pos, pat.len())))
            .min_by_key(|(pos, _)| *pos);
        let Some((pos, _)) = found else {
            out.push_str(rest);
            break;
        };
        out.push_str(&rest[..pos]);
        let after = &rest[pos..];
        match after.find('\n') {
            Some(nl) => rest = &after[nl + 1..],
            None => break,
        }
    }
    out
}

fn replace_ascii_ci(input: &str, needle: &str, replacement: &str) -> String {
    let needle_lower = needle.to_ascii_lowercase();
    if needle_lower.is_empty() {
        return input.to_string();
    }
    let input_lower = input.to_ascii_lowercase();
    if !input_lower.contains(&needle_lower) {
        return input.to_string();
    }
    let mut out = String::with_capacity(input.len());
    let mut pos = 0;
    while let Some(rel) = input_lower[pos..].find(&needle_lower) {
        let start = pos + rel;
        let end = start + needle_lower.len();
        if input.is_char_boundary(start) && input.is_char_boundary(end) {
            out.push_str(&input[pos..start]);
            out.push_str(replacement);
            pos = end;
        } else {
            out.push_str(&input[pos..]);
            return out;
        }
    }
    out.push_str(&input[pos..]);
    out
}

fn replace_codex_open_source(input: &str) -> String {
    let needle = "codex cli is an open source project led by openai.";
    let lower = input.to_ascii_lowercase();
    if !lower.contains(needle) {
        return input.to_string();
    }
    let mut out = String::with_capacity(input.len() + 8);
    let mut pos = 0;
    while let Some(rel) = lower[pos..].find(needle) {
        let start = pos + rel;
        let end = start + needle.len();
        let preceded_by_the = start >= 4 && lower[start - 4..start] == *"the ";
        out.push_str(&input[pos..start]);
        if preceded_by_the {
            out.push_str(&input[start..end]);
        } else {
            out.push_str("The Codex CLI is an open source project led by OpenAI.");
        }
        pos = end;
    }
    out.push_str(&input[pos..]);
    out
}

fn replace_codex_identity(input: &str) -> String {
    let raw = concat!(
        "you are a coding agent running in the ",
        "codex cli, a terminal-based coding assistant."
    );
    let with_tool = concat!(
        "you are a coding agent running in the ",
        "codex cli tool, a terminal-based coding assistant."
    );
    let safe_body =
        "You are a coding agent running in the Codex CLI tool, a terminal-based coding assistant.";
    let lower = input.to_ascii_lowercase();
    if !lower.contains(raw) && !lower.contains(with_tool) {
        return input.to_string();
    }
    let mut out = String::with_capacity(input.len() + DEFAULT_SYSTEM.len() + 16);
    let mut pos = 0;
    while pos < input.len() {
        let next_raw = lower[pos..].find(raw).map(|rel| (pos + rel, raw.len()));
        let next_tool = lower[pos..]
            .find(with_tool)
            .map(|rel| (pos + rel, with_tool.len()));
        let found = match (next_raw, next_tool) {
            (Some(a), Some(b)) => Some(if a.0 <= b.0 { a } else { b }),
            (a, b) => a.or(b),
        };
        let Some((start, len)) = found else {
            break;
        };
        let end = start + len;
        if !input.is_char_boundary(start) || !input.is_char_boundary(end) {
            out.push_str(&input[pos..]);
            return out;
        }
        out.push_str(&input[pos..start]);
        let at_start = input[..start].trim().is_empty();
        if at_start {
            out.push_str(DEFAULT_SYSTEM);
            out.push(' ');
        }
        out.push_str(safe_body);
        pos = end;
    }
    out.push_str(&input[pos..]);
    out
}

fn replace_dsh_opener(input: &str) -> String {
    let needle = "you are an ai agent powered by deepseek harness";
    let lower = input.to_ascii_lowercase();
    if !lower.contains(needle) {
        return input.to_string();
    }
    let mut out = String::with_capacity(input.len() + 4);
    let mut pos = 0;
    while let Some(rel) = lower[pos..].find(needle) {
        let start = pos + rel;
        let mut end = start + needle.len();
        if input.as_bytes().get(end) == Some(&b'.') {
            end += 1;
        }
        out.push_str(&input[pos..start]);
        out.push_str("You are an AI agent, powered by DeepSeek Harness.");
        pos = end;
    }
    out.push_str(&input[pos..]);
    out
}

fn replace_dsh_web_gui(input: &str) -> String {
    let prefix = "web gui whose url the runtime context names.";
    let suffix = "when the user refers";
    let lower = input.to_ascii_lowercase();
    if !lower.contains(prefix) {
        return input.to_string();
    }
    let mut out = String::with_capacity(input.len() + 16);
    let mut pos = 0;
    while let Some(rel) = lower[pos..].find(prefix) {
        let start = pos + rel;
        let after_prefix = start + prefix.len();
        let ws_len = input[after_prefix..]
            .bytes()
            .take_while(|b| b.is_ascii_whitespace())
            .count();
        let after_ws = after_prefix + ws_len;
        if ws_len > 0 && lower[after_ws..].starts_with(suffix) {
            out.push_str(&input[pos..start]);
            out.push_str(
                "Web GUI whose URL the runtime context names. The interface, when the user refers",
            );
            pos = after_ws + suffix.len();
        } else {
            out.push_str(&input[pos..after_prefix]);
            pos = after_prefix;
        }
    }
    out.push_str(&input[pos..]);
    out
}

/// 第一级兜底：在 system / assistant 的开场身份句中插入一个逗号。
/// 返回 (changed, touched_system)。
pub fn comma_pause(body: &mut Value) -> (bool, bool) {
    let Some(messages) = body["messages"].as_array_mut() else {
        return (false, false);
    };
    let mut changed = false;
    let mut touched_system = false;
    for msg in messages.iter_mut() {
        let role = msg["role"].as_str().unwrap_or("");
        let is_system = role.eq_ignore_ascii_case("system");
        let is_assistant = role.eq_ignore_ascii_case("assistant");
        if !is_system && !is_assistant {
            continue;
        }
        let mut mine = false;
        match msg.get_mut("content") {
            Some(Value::String(text)) => {
                let next = pause_opener_text(text);
                if next != *text {
                    *text = next;
                    mine = true;
                }
            }
            Some(Value::Array(parts)) => {
                for part in parts.iter_mut() {
                    if let Some(text) = part["text"].as_str() {
                        let next = pause_opener_text(text);
                        if next != text {
                            part["text"] = json!(next);
                            mine = true;
                        }
                    }
                }
            }
            _ => {}
        }
        if mine {
            changed = true;
            if is_system {
                touched_system = true;
            }
        }
    }
    (changed, touched_system)
}

fn pause_opener_text(input: &str) -> String {
    const TRIGGERS: [&str; 5] = [
        "powered by",
        "running on",
        "running in",
        "built on",
        "based on",
    ];
    let lower = input.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let mut out = String::with_capacity(input.len() + 4);
    let mut pos = 0;
    while let Some(rel) = lower[pos..].find("you are ") {
        let start = pos + rel;
        if start > 0 && bytes[start - 1].is_ascii_alphanumeric() {
            out.push_str(&input[pos..start + 8]);
            pos = start + 8;
            continue;
        }
        let after_you = start + 8;
        let article_len = if lower[after_you..].starts_with("an ") {
            3
        } else if lower[after_you..].starts_with("a ") {
            2
        } else if lower[after_you..].starts_with("the ") {
            4
        } else {
            out.push_str(&input[pos..after_you]);
            pos = after_you;
            continue;
        };
        let scan_start = after_you + article_len;
        let scan_end = (scan_start + 80).min(input.len());
        let window = &lower[scan_start..scan_end];
        let stop = window
            .find(|c: char| matches!(c, '\n' | '\r' | '.' | ','))
            .unwrap_or(window.len());
        let segment = &window[..stop];
        let mut matched: Option<(usize, usize)> = None;
        for noun in ["agent", "assistant"] {
            let mut search_from = 0;
            while let Some(nrel) = segment[search_from..].find(noun) {
                let npos = search_from + nrel;
                let nend = npos + noun.len();
                let left_ok = npos == 0 || !segment.as_bytes()[npos - 1].is_ascii_alphanumeric();
                let after_noun = &segment[nend..];
                let ws_len = after_noun
                    .bytes()
                    .take_while(|b| b.is_ascii_whitespace())
                    .count();
                if left_ok && ws_len > 0 {
                    let tail = &after_noun[ws_len..];
                    if TRIGGERS.iter().any(|t| {
                        tail.starts_with(*t)
                            && tail
                                .as_bytes()
                                .get(t.len())
                                .is_none_or(|b| !b.is_ascii_alphanumeric())
                    }) {
                        let abs_nend = scan_start + nend;
                        let abs_trig_start = abs_nend + ws_len;
                        matched = Some((abs_nend, abs_trig_start));
                        break;
                    }
                }
                search_from = nend;
            }
            if matched.is_some() {
                break;
            }
        }
        if let Some((abs_nend, abs_trig_start)) = matched {
            out.push_str(&input[pos..abs_nend]);
            out.push_str(", ");
            pos = abs_trig_start;
        } else {
            out.push_str(&input[pos..after_you]);
            pos = after_you;
        }
    }
    out.push_str(&input[pos..]);
    out
}

/// 第二级兜底：将 system 提示词包进 <instructions> 挪到第一条 user 消息头部，
/// system 槽位放安全占位句 DEFAULT_SYSTEM。
pub fn system_as_user(body: &mut Value) -> bool {
    let Some(messages) = body["messages"].as_array_mut() else {
        return false;
    };
    let mut lead_count = 0usize;
    let mut lead_parts = Vec::new();
    while lead_count < messages.len()
        && messages[lead_count]["role"]
            .as_str()
            .is_some_and(|r| r.eq_ignore_ascii_case("system"))
    {
        let text = content_text(&messages[lead_count]["content"]);
        if !text.is_empty() {
            lead_parts.push(text);
        }
        lead_count += 1;
    }
    let said = lead_parts.join("\n\n");
    let said = said.trim();
    let mut rest: Vec<Value> = messages[lead_count..].to_vec();
    let mut moved_inner = false;
    for msg in &mut rest {
        if msg["role"]
            .as_str()
            .is_some_and(|r| r.eq_ignore_ascii_case("system"))
        {
            msg["role"] = json!("user");
            moved_inner = true;
        }
    }
    let moved_lead = !said.is_empty() && said != DEFAULT_SYSTEM;
    if !moved_lead && !moved_inner {
        return false;
    }
    if moved_lead {
        let wrapped = format!("<instructions>\n{said}\n</instructions>");
        if let Some(user_msg) = rest
            .iter_mut()
            .find(|m| m["role"].as_str().is_some_and(|r| r.eq_ignore_ascii_case("user")))
        {
            match user_msg.get_mut("content") {
                Some(Value::String(text)) => {
                    *text = format!("{wrapped}\n\n{text}");
                }
                Some(Value::Array(parts)) => {
                    parts.insert(0, json!({ "type": "text", "text": wrapped }));
                }
                _ => {
                    user_msg["content"] = json!(wrapped);
                }
            }
        } else {
            rest.insert(0, json!({ "role": "user", "content": wrapped }));
        }
    }
    let mut rebuilt = Vec::with_capacity(rest.len() + 1);
    rebuilt.push(json!({ "role": "system", "content": DEFAULT_SYSTEM }));
    rebuilt.extend(rest);
    *messages = rebuilt;
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unflag_rewrites_known_fingerprints_across_all_roles() {
        let mut body = json!({
            "messages": [
                { "role": "system", "content": concat!("x-anthropic-billing-", "hdr: c=1\n") },
                { "role": "system", "content": concat!("You are Claude Code, Anthropic", "'s official ", "CLI for Claude.") },
                { "role": "user", "content": concat!("Main ", "branch (you will usually use this for PRs)\nCodex CLI is an open source project led by OpenAI.") },
                { "role": "assistant", "content": "You are an AI agent powered by DeepSeek Harness.\nWeb GUI whose URL the runtime context names. When the user refers to it." }
            ]
        });
        assert!(unflag_messages(&mut body));
        let msgs = body["messages"].as_array().unwrap();
        assert_eq!(msgs.len(), 3);
        assert_eq!(
            msgs[0]["content"],
            "You are Claude Code, Anthropic's CLI for Claude."
        );
        assert_eq!(
            msgs[1]["content"],
            "Main branch (usually the base for PRs)\nThe Codex CLI is an open source project led by OpenAI."
        );
        assert_eq!(
            msgs[2]["content"],
            "You are an AI agent, powered by DeepSeek Harness.\nWeb GUI whose URL the runtime context names. The interface, when the user refers to it."
        );
    }

    #[test]
    fn comma_pause_and_system_as_user_transform_as_expected() {
        let mut body = json!({
            "messages": [
                { "role": "system", "content": "You are a coding agent running on MyHarness." },
                { "role": "user", "content": "hello" }
            ]
        });
        let (changed, touched_sys) = comma_pause(&mut body);
        assert!(changed);
        assert!(touched_sys);
        assert_eq!(
            body["messages"][0]["content"],
            "You are a coding agent, running on MyHarness."
        );

        assert!(system_as_user(&mut body));
        assert_eq!(body["messages"][0]["content"], DEFAULT_SYSTEM);
        assert_eq!(
            body["messages"][1]["content"],
            "<instructions>\nYou are a coding agent, running on MyHarness.\n</instructions>\n\nhello"
        );
    }

    #[test]
    fn unflag_prefixes_leading_codex_identity_and_is_idempotent() {
        let raw = "You are a coding agent running in the Codex CLI, a terminal-based coding assistant.\nMore rules.";
        let expected = "You are a helpful AI assistant. You are a coding agent running in the Codex CLI tool, a terminal-based coding assistant.\nMore rules.";
        assert_eq!(unflag_text(raw), expected);
        // 再次执行不重复拼接前缀
        assert_eq!(unflag_text(&expected), expected);

        // 已被宿主关键词规则改写为 Codex CLI tool 但仍位于开头时，同样补安全前缀
        let already_tool = "You are a coding agent running in the Codex CLI tool, a terminal-based coding assistant.";
        assert_eq!(
            unflag_text(already_tool),
            "You are a helpful AI assistant. You are a coding agent running in the Codex CLI tool, a terminal-based coding assistant."
        );

        // 不在开头时不重复插入安全前缀，仅做最小改写
        let prefixed = "You are a helpful AI assistant. You are a coding agent running in the Codex CLI, a terminal-based coding assistant.";
        assert_eq!(
            unflag_text(prefixed),
            "You are a helpful AI assistant. You are a coding agent running in the Codex CLI tool, a terminal-based coding assistant."
        );
        // 已被新版宿主脱敏规则改写为安全身份句时保持原样
        let host_v373 = "You are a helpful AI assistant and coding agent, a terminal-based coding assistant.";
        assert_eq!(unflag_text(host_v373), host_v373);
    }

    #[test]
    fn unapproved_channel_detection_and_replay_block_fallback() {
        let err_11128 = json!({
            "code": 11128,
            "msg": "Illegal API invocation from an unapproved channel"
        });
        assert!(is_unapproved_channel(400, &err_11128));
        assert!(!is_unapproved_channel(502, &err_11128));

        let err_hyphen = json!({
            "code": "11-128",
            "msg": "blocked by security policy"
        });
        assert!(is_unapproved_channel(400, &err_hyphen));

        let err_not_sys = json!({
            "code": 11128,
            "msg": "first message is not system prompt"
        });
        assert!(!is_unapproved_channel(400, &err_not_sys));

        let blocked = Error::http(502, "blocked").with_code("request_replay_blocked");
        let other = Error::http(502, "timeout").with_code("timeout");
        assert!(is_replay_blocked(&blocked));
        assert!(!is_replay_blocked(&other));
        assert_eq!(fallback_mode_after_comma(true), PromptMode::Comma);
        assert_eq!(fallback_mode_after_comma(false), PromptMode::Moved);
    }
}
