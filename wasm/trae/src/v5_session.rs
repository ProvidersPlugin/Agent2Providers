//! Trae CN Agent v5 跨轮会话延续（`Scope::Conversation`，TTL 30 分钟）。
//!
//! 解决多轮对话与工具循环中重复发送全量历史导致的带宽浪费、提示词缓存失效与 `[U002]` 风险：
//! - 路径 A（工具循环续接）：沿用原 `turn`，增量提交 `input.tool_results`（仅限上轮全为原生 `DeferExecuteTool` 且工具结果不含图片）；
//! - 路径 B（多轮 `user` 续聊）：沿用 `context_id` / `history_ids` / `conversation_id`，生成新的 `user_message_id` / `agent_run_id`，增量提交 `input.user_message`（支持已上传内联图片）；
//! - 任意指纹不匹配、外链图片或首帧前失败均自动清除状态并无感回退全量请求。

use std::collections::{HashMap, HashSet};

use agent2api_wasm_sdk::{self as sdk, json, Result, Value};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::{
    agent_v3,
    agent_v3_tools::OfferedTool,
    catalog::Route,
    credentials, media,
    payload::Prepared,
    util,
    v5::{self, V5ContinuationContext},
};

pub const SESSION_KEY: &str = "v5-session";
pub const SESSION_SCHEMA: u32 = 1;
pub const SESSION_TTL_MS: i64 = 1_800_000;
const STATE_VERSION: u32 = 1;

pub type V5Continuation = V5ContinuationContext;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PendingCall {
    pub client_id: String,
    pub upstream_id: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct V5SessionState {
    pub version: u32,
    pub binding: String,
    pub route_sig: String,
    pub tools_digest: String,
    pub system_digest: String,
    /// 上一轮提交到上游时的非 system/developer 消息数量。
    pub msg_count: usize,
    /// 截止到上一轮全部非 system/developer 消息前缀（`0..msg_count`）的确定性 SHA-256 摘要。
    pub prefix_digest: String,
    pub context_id: String,
    pub history_ids: Vec<String>,
    pub continuation: V5Continuation,
    pub pending_calls: Vec<PendingCall>,
    pub can_continue_user: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResumeMode {
    ToolLoop,
    UserFollowUp,
}

pub struct V5ResumedRequest {
    #[allow(dead_code)]
    pub mode: ResumeMode,
    pub body: Value,
    pub user_message_id: String,
    pub offered: Vec<OfferedTool>,
    pub declared: HashSet<String>,
    pub continuation: V5Continuation,
    pub context_id: String,
    pub history_ids: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct SessionFingerprint {
    pub binding: String,
    pub route_sig: String,
    pub tools_digest: String,
    pub system_digest: String,
    pub msg_count: usize,
    pub prefix_digest: String,
}

fn role_of(msg: &Value) -> String {
    msg.get("role")
        .and_then(Value::as_str)
        .unwrap_or("user")
        .trim()
        .to_ascii_lowercase()
}

fn is_system_role(msg: &Value) -> bool {
    matches!(role_of(msg).as_str(), "system" | "developer")
}

fn hash_str(h: &mut Sha256, s: &str) {
    h.update((s.len() as u64).to_le_bytes());
    h.update(s.as_bytes());
}

fn hash_canonical_json(h: &mut Sha256, value: &Value) {
    match value {
        Value::Null => h.update(b"N"),
        Value::Bool(b) => h.update(if *b { b"T" } else { b"F" }),
        Value::Number(n) => {
            h.update(b"#");
            hash_str(h, &n.to_string());
        }
        Value::String(s) => {
            h.update(b"S");
            hash_str(h, s);
        }
        Value::Array(arr) => {
            h.update(b"[");
            h.update((arr.len() as u64).to_le_bytes());
            for item in arr {
                hash_canonical_json(h, item);
            }
            h.update(b"]");
        }
        Value::Object(map) => {
            h.update(b"{");
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            h.update((keys.len() as u64).to_le_bytes());
            for k in keys {
                hash_str(h, k);
                hash_canonical_json(h, &map[k]);
            }
            h.update(b"}");
        }
    }
}

fn hash_content_normalized(h: &mut Sha256, content: Option<&Value>, trim_text: bool) {
    match content {
        None | Some(Value::Null) => h.update(b"C0"),
        Some(Value::String(s)) => {
            h.update(b"CS");
            let text = if trim_text { s.trim() } else { s.as_str() };
            hash_str(h, text);
        }
        Some(Value::Array(parts)) => {
            h.update(b"CA");
            let mut items: Vec<(&'static str, String)> = Vec::new();
            for part in parts {
                if media::is_image_part(part) {
                    if let Some(img) = media::extract_inline_image(part) {
                        items.push(("img_sha", img.sha256));
                    } else {
                        let url = part
                            .get("image_url")
                            .and_then(Value::as_str)
                            .or_else(|| part.pointer("/image_url/url").and_then(Value::as_str))
                            .or_else(|| part.get("url").and_then(Value::as_str))
                            .unwrap_or("");
                        items.push(("img_url", url.to_string()));
                    }
                } else {
                    let raw = if let Some(s) = part.as_str() {
                        s
                    } else {
                        part.get("text")
                            .or_else(|| part.get("content"))
                            .and_then(Value::as_str)
                            .unwrap_or("")
                    };
                    let text = if trim_text { raw.trim() } else { raw };
                    if !text.is_empty() {
                        items.push(("txt", text.to_string()));
                    }
                }
            }
            h.update((items.len() as u64).to_le_bytes());
            for (tag, val) in items {
                hash_str(h, tag);
                hash_str(h, &val);
            }
        }
        Some(other) => {
            h.update(b"CO");
            hash_canonical_json(h, other);
        }
    }
}

fn extract_tool_call_tuple(call: &Value) -> (String, String, String) {
    let id = call
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    let fn_obj = call
        .get("function")
        .or_else(|| call.get("function_call"))
        .unwrap_or(call);
    let name = fn_obj
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    let args = match fn_obj.get("arguments") {
        Some(Value::String(s)) => s.trim().to_string(),
        Some(v) if !v.is_null() => v.to_string(),
        _ => String::new(),
    };
    (id, name, args)
}

fn hash_message(h: &mut Sha256, msg: &Value) {
    let role = role_of(msg);
    h.update(b"M:");
    hash_str(h, &role);
    // 对 assistant 忽略 reasoning_content/reasoning，并对文本做 trim 宽容匹配，
    // 兼容客户端回传历史时增减空白或附加/移除思考文本。
    hash_content_normalized(h, msg.get("content"), true);
    if role == "assistant" {
        let calls: Vec<(String, String, String)> = msg
            .get("tool_calls")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .map(extract_tool_call_tuple)
            .collect();
        h.update((calls.len() as u64).to_le_bytes());
        for (id, name, args) in calls {
            hash_str(h, &id);
            hash_str(h, &name);
            hash_str(h, &args);
        }
    } else if role == "tool" || role == "function" {
        let id = msg
            .get("tool_call_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let name = msg
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        hash_str(h, id);
        hash_str(h, name);
    }
}

pub fn digest_messages(messages: &[&Value]) -> String {
    let mut h = Sha256::new();
    h.update((messages.len() as u64).to_le_bytes());
    for msg in messages {
        hash_message(&mut h, msg);
    }
    util::hex(&h.finalize())
}

pub fn compute_route_sig(prepared: &Prepared, route: &Route, offered: &[OfferedTool]) -> String {
    let cfg = v5::resolve_v5_model(route);
    let fn_name = if !offered.is_empty() && route.function.trim().is_empty() {
        "solo_agent"
    } else {
        route.function.trim()
    };
    let mode_type = if v5::is_max_route(route) { 2 } else { 0 };
    let effort = v5::v5_reasoning_level(prepared.asked_effort(), route);
    format!("{cfg}|{fn_name}|{mode_type}|{effort}")
}

pub fn compute_tools_digest(offered: &[OfferedTool], declared: &HashSet<String>) -> String {
    let mut h = Sha256::new();
    let mut decl_sorted: Vec<&str> = declared.iter().map(String::as_str).collect();
    decl_sorted.sort_unstable();
    h.update(b"D:");
    h.update((decl_sorted.len() as u64).to_le_bytes());
    for name in decl_sorted {
        hash_str(&mut h, name);
    }

    let mut off_sorted: Vec<&OfferedTool> = offered.iter().collect();
    off_sorted.sort_by(|a, b| a.name.cmp(&b.name));
    h.update(b"O:");
    h.update((off_sorted.len() as u64).to_le_bytes());
    for tool in off_sorted {
        hash_str(&mut h, &tool.name);
        hash_str(&mut h, &tool.description);
        match &tool.parameters {
            Value::String(s) => match serde_json::from_str::<Value>(s) {
                Ok(parsed) => hash_canonical_json(&mut h, &parsed),
                Err(_) => hash_str(&mut h, s),
            },
            other => hash_canonical_json(&mut h, other),
        }
    }
    util::hex(&h.finalize())
}

pub fn compute_system_digest(messages: &[Value]) -> String {
    let mut h = Sha256::new();
    let sys: Vec<&Value> = messages.iter().filter(|m| is_system_role(m)).collect();
    h.update((sys.len() as u64).to_le_bytes());
    for msg in sys {
        hash_content_normalized(&mut h, msg.get("content"), true);
    }
    util::hex(&h.finalize())
}

pub fn non_system_messages(messages: &[Value]) -> Vec<&Value> {
    messages.iter().filter(|m| !is_system_role(m)).collect()
}

pub fn declared_tool_set(prepared: &Prepared) -> HashSet<String> {
    prepared
        .tools()
        .into_iter()
        .flatten()
        .filter_map(|item| {
            item.pointer("/function/name")
                .or_else(|| item.get("name"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        })
        .collect()
}

impl SessionFingerprint {
    pub fn compute(
        prepared: &Prepared,
        secret: &Value,
        route: &Route,
        offered: &[OfferedTool],
        declared: &HashSet<String>,
    ) -> Self {
        let non_sys = non_system_messages(prepared.messages());
        Self {
            binding: credentials::binding(secret),
            route_sig: compute_route_sig(prepared, route, offered),
            tools_digest: compute_tools_digest(offered, declared),
            system_digest: compute_system_digest(prepared.messages()),
            msg_count: non_sys.len(),
            prefix_digest: digest_messages(&non_sys),
        }
    }

    pub fn into_state(
        self,
        context_id: String,
        history_ids: Vec<String>,
        continuation: V5Continuation,
        pending_calls: Vec<PendingCall>,
        can_continue_user: bool,
    ) -> V5SessionState {
        V5SessionState {
            version: STATE_VERSION,
            binding: self.binding,
            route_sig: self.route_sig,
            tools_digest: self.tools_digest,
            system_digest: self.system_digest,
            msg_count: self.msg_count,
            prefix_digest: self.prefix_digest,
            context_id,
            history_ids,
            continuation,
            pending_calls,
            can_continue_user,
        }
    }
}

fn extract_tool_message_text(msg: &Value) -> Option<String> {
    match msg.get("content") {
        None | Some(Value::Null) => Some(String::new()),
        Some(Value::String(s)) => Some(s.clone()),
        Some(Value::Array(parts)) => {
            let mut texts = Vec::with_capacity(parts.len());
            for part in parts {
                if media::is_image_part(part) {
                    return None;
                }
                if let Some(s) = part.as_str() {
                    texts.push(s);
                } else if let Some(s) = part
                    .get("text")
                    .or_else(|| part.get("content"))
                    .and_then(Value::as_str)
                {
                    texts.push(s);
                }
            }
            Some(texts.join("\n"))
        }
        Some(other) => Some(other.to_string()),
    }
}

/// 纯函数续接规划器：校验指纹与新增尾部，按路径 A（工具循环）或路径 B（多轮 user 续聊）构造增量请求。
pub fn plan_resume(
    state: &V5SessionState,
    prepared: &Prepared,
    secret: &Value,
    route: &Route,
    uploaded_images: &HashMap<String, String>,
    mut gen_user_turn_ids: impl FnMut() -> Result<(String, String)>,
) -> Result<Option<V5ResumedRequest>> {
    if state.version != STATE_VERSION
        || state.context_id.is_empty()
        || state.history_ids.is_empty()
    {
        return Ok(None);
    }
    let cfg = v5::resolve_v5_model(route);
    if cfg.is_empty() {
        return Ok(None);
    }

    let offered = agent_v3::offered_tools(prepared.tools(), prepared.tool_choice());
    let declared = declared_tool_set(prepared);
    let binding = credentials::binding(secret);
    let route_sig = compute_route_sig(prepared, route, &offered);
    let tools_digest = compute_tools_digest(&offered, &declared);
    let system_digest = compute_system_digest(prepared.messages());

    if state.binding != binding
        || state.route_sig != route_sig
        || state.tools_digest != tools_digest
        || state.system_digest != system_digest
    {
        return Ok(None);
    }

    let non_sys = non_system_messages(prepared.messages());
    if non_sys.len() < state.msg_count + 2 {
        return Ok(None);
    }
    if digest_messages(&non_sys[..state.msg_count]) != state.prefix_digest {
        return Ok(None);
    }

    let tail = &non_sys[state.msg_count..];
    if role_of(tail[0]) != "assistant" {
        return Ok(None);
    }

    // 路径 A：工具循环续接（沿用原 turn，增量提交 input.tool_results）
    if !state.pending_calls.is_empty() {
        let Some(asst_calls) = tail[0].get("tool_calls").and_then(Value::as_array) else {
            return Ok(None);
        };
        if asst_calls.len() != state.pending_calls.len() {
            return Ok(None);
        }
        let asst_ids: HashSet<&str> = asst_calls
            .iter()
            .filter_map(|c| c.get("id").and_then(Value::as_str).map(str::trim))
            .filter(|id| !id.is_empty())
            .collect();
        if asst_ids.len() != state.pending_calls.len()
            || !state
                .pending_calls
                .iter()
                .all(|pc| asst_ids.contains(pc.client_id.as_str()))
        {
            return Ok(None);
        }

        let tool_msgs = &tail[1..];
        if tool_msgs.len() != state.pending_calls.len() {
            return Ok(None);
        }
        let mut tool_outputs: HashMap<&str, String> = HashMap::with_capacity(tool_msgs.len());
        for msg in tool_msgs {
            if role_of(msg) != "tool" {
                return Ok(None);
            }
            let Some(cid) = msg
                .get("tool_call_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                return Ok(None);
            };
            if !asst_ids.contains(cid) || tool_outputs.contains_key(cid) {
                return Ok(None);
            }
            let Some(text) = extract_tool_message_text(msg) else {
                // 工具结果包含图片，退回全量走多模态上传链路。
                return Ok(None);
            };
            tool_outputs.insert(cid, text);
        }

        let mut results = Vec::with_capacity(state.pending_calls.len());
        for pc in &state.pending_calls {
            let Some(content) = tool_outputs.get(pc.client_id.as_str()) else {
                return Ok(None);
            };
            results.push(json!({
                "tool_call_id": pc.upstream_id,
                "tool_name": "DeferExecuteTool",
                "status": "success",
                "content": content,
                "is_truncated": false,
            }));
        }

        let conv_id = state.continuation.turn["conversation_id"]
            .as_str()
            .map(str::trim)
            .unwrap_or("");
        if conv_id.is_empty() {
            return Ok(None);
        }
        let umid = state.continuation.turn["user_message_id"]
            .as_str()
            .unwrap_or("")
            .to_string();
        let body = v5::build_continuation_payload(
            &state.context_id,
            &state.history_ids,
            &state.continuation,
            json!({
                "tool_results": {
                    "results": results,
                    "materials": { "goal": { "reason": 4 }, "session_initial_items": Value::Null }
                }
            }),
        );
        return Ok(Some(V5ResumedRequest {
            mode: ResumeMode::ToolLoop,
            body,
            user_message_id: umid,
            offered,
            declared,
            continuation: state.continuation.clone(),
            context_id: state.context_id.clone(),
            history_ids: state.history_ids.clone(),
        }));
    }

    // 路径 B：多轮 user 续聊（沿用 conversation_id，刷新 user_message_id 与 agent_run_id）
    if !state.can_continue_user {
        return Ok(None);
    }
    if tail[0]
        .get("tool_calls")
        .and_then(Value::as_array)
        .is_some_and(|calls| !calls.is_empty())
    {
        return Ok(None);
    }
    let user_tail = &tail[1..];
    if user_tail.is_empty() || !user_tail.iter().all(|m| role_of(m) == "user") {
        return Ok(None);
    }
    let conv_id = state.continuation.turn["conversation_id"]
        .as_str()
        .map(str::trim)
        .unwrap_or("");
    if conv_id.is_empty() {
        return Ok(None);
    }

    let sees = route.supports_images != Some(false);
    let tail_owned: Vec<Value> = user_tail.iter().map(|m| (*m).clone()).collect();
    let Some(flat) = media::flatten_messages(&tail_owned, sees) else {
        return Ok(None);
    };
    if flat.has_unuploadable || flat.prompt.trim().is_empty() {
        return Ok(None);
    }
    let mut image_ids = Vec::with_capacity(flat.images.len());
    for img in &flat.images {
        let Some(id) = uploaded_images.get(&img.sha256) else {
            return Ok(None);
        };
        image_ids.push(id.clone());
    }

    let (new_umid, new_run_id) = gen_user_turn_ids()?;
    let mut next_cont = state.continuation.clone();
    next_cont.turn = json!({
        "user_message_id": new_umid,
        "conversation_id": conv_id,
        "agent_run_id": new_run_id,
    });
    if v5::should_set_after_compaction(v5::is_max_route(route), flat.prompt.len()) {
        next_cont.after_compaction = true;
    }

    let mut user_msgs = vec![json!({ "type": "text", "text_content": flat.prompt })];
    for id in image_ids {
        user_msgs.push(json!({ "type": "image", "image_id": id }));
    }
    let body = v5::build_continuation_payload(
        &state.context_id,
        &state.history_ids,
        &next_cont,
        json!({ "user_message": { "messages": user_msgs } }),
    );
    Ok(Some(V5ResumedRequest {
        mode: ResumeMode::UserFollowUp,
        body,
        user_message_id: new_umid,
        offered,
        declared,
        continuation: next_cont,
        context_id: state.context_id.clone(),
        history_ids: state.history_ids.clone(),
    }))
}

pub fn load(conversation: &str) -> Option<V5SessionState> {
    if conversation.trim().is_empty() {
        return None;
    }
    let snap = sdk::state::conversation_get(conversation, SESSION_KEY, SESSION_SCHEMA).ok()?;
    if !snap.compatible || snap.value.is_null() {
        return None;
    }
    let state: V5SessionState = serde_json::from_value(snap.value).ok()?;
    (state.version == STATE_VERSION).then_some(state)
}

pub fn save(conversation: &str, state: &V5SessionState) {
    if conversation.trim().is_empty() {
        return;
    }
    let Ok(val) = serde_json::to_value(state) else {
        return;
    };
    for _ in 0..2 {
        let Ok(snap) = sdk::state::conversation_get(conversation, SESSION_KEY, SESSION_SCHEMA)
        else {
            return;
        };
        if !snap.compatible {
            return;
        }
        if sdk::state::conversation_compare_exchange(
            conversation,
            SESSION_KEY,
            SESSION_SCHEMA,
            snap.revision,
            val.clone(),
            SESSION_TTL_MS,
        )
        .unwrap_or(false)
        {
            return;
        }
    }
}

pub fn clear(conversation: &str) {
    if conversation.trim().is_empty() {
        return;
    }
    let Ok(snap) = sdk::state::conversation_get(conversation, SESSION_KEY, SESSION_SCHEMA) else {
        return;
    };
    if !snap.compatible || snap.value.is_null() {
        return;
    }
    let _ = sdk::state::conversation_compare_exchange(
        conversation,
        SESSION_KEY,
        SESSION_SCHEMA,
        snap.revision,
        Value::Null,
        1,
    );
}

pub fn try_resume(
    conversation: &str,
    prepared: &Prepared,
    secret: &Value,
    route: &Route,
    uploaded_images: &HashMap<String, String>,
) -> Result<Option<V5ResumedRequest>> {
    let Some(state) = load(conversation) else {
        return Ok(None);
    };
    plan_resume(&state, prepared, secret, route, uploaded_images, || {
        Ok((util::random_hex(12)?, format!("arun_{}", util::random_hex(10)?)))
    })
}

#[cfg(test)]
#[path = "v5_session_tests.rs"]
mod tests;
