//! Trae CN 官方图片资源三步上传（v5 / Agent v3 共用）与多模态消息扁平化。
//!
//! 流程对齐官方 IDE：
//! 1. `POST https://api5-normal.mchost.guru/api/ide/v1/get_resource_upload_url`
//! 2. `PUT  https://<upload_host>/<store_uri>`（仅带存储凭证、Content-CRC32 与 Content-Type，不发送账号令牌）
//! 3. `POST https://api5-normal.mchost.guru/api/ide/v1/commit_resource_upload_result`（失败非致命）
//!
//! 仅上传当前活跃轮次（最后一次 assistant 之后及最近连续 user 段）的内联图片，
//! 历史旧图保留文字占位不重复上传；同一账号同一图片 1 小时内复用已上传 `image_id`。

use std::collections::HashMap;

use agent2api_wasm_sdk::{self as sdk, http, json, state::Scope, Error, Result, Value};
use base64::{engine::general_purpose::STANDARD, Engine};

use super::{agent_v3, client, credentials, endpoints, errors, util};

pub const OLD_IMAGE_PLACEHOLDER: &str = "[历史图片（早前轮次已发过，本轮未重新附上）]";
pub const UNSEEN_IMAGE_PLACEHOLDER: &str = "[an image, which this model can't see]";

const CACHE_KEY: &str = "uploaded-images";
const CACHE_TTL_MS: i64 = 60 * 60 * 1000;
const CACHE_MAX_ENTRIES: usize = 32;
const MAX_IMAGE_BYTES: usize = 20 * 1024 * 1024;
const MAX_ACTIVE_IMAGES: usize = 24;
/// 历史 assistant reasoning 带入拍平 prompt 的总预算上限（字节）。
const MAX_HISTORY_REASONING_BYTES: usize = 512 * 1024;
/// 基础 prompt 很小时也允许带入的最小 reasoning 预算。
const MIN_HISTORY_REASONING_BYTES: usize = 32 * 1024;
/// 单个历史 assistant 轮次最多带入的 reasoning 字节数。
const MAX_REASONING_TURN_BYTES: usize = 32 * 1024;
/// 最多带入的历史 assistant 轮次数（安全上限，实际主要由字节预算约束）。
const MAX_REASONING_TURNS: usize = 64;
/// 计算上下文余量时给输出、工具规则与模板预留的安全边距。
const REASONING_BUDGET_MARGIN_BYTES: usize = 64 * 1024;
/// 剩余预算低于此值时不再带入更早的思考，避免产生无意义的碎片。
const REASONING_MIN_CHUNK_BYTES: usize = 256;
const INTERNAL_REASONING_LABEL: &str = "[Assistant internal reasoning - reference only; never repeat this label or text in your reply]";
const REASONING_TRUNCATION_MARKER: &str = "\n…\n";
const UPLOAD_META_TIMEOUT_MS: u64 = 15_000;
const UPLOAD_PUT_TIMEOUT_MS: u64 = 30_000;
const UPLOAD_COMMIT_TIMEOUT_MS: u64 = 10_000;

const fn make_crc32_table() -> [u32; 256] {
    let mut table = [0u32; 256];
    let mut i = 0u32;
    while i < 256 {
        let mut c = i;
        let mut bit = 0;
        while bit < 8 {
            c = if c & 1 != 0 {
                0xEDB8_8320 ^ (c >> 1)
            } else {
                c >> 1
            };
            bit += 1;
        }
        table[i as usize] = c;
        i += 1;
    }
    table
}

const CRC32_TABLE: [u32; 256] = make_crc32_table();

pub fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &byte in data {
        let idx = ((crc ^ u32::from(byte)) & 0xFF) as usize;
        crc = CRC32_TABLE[idx] ^ (crc >> 8);
    }
    !crc
}

pub fn crc32_hex(data: &[u8]) -> String {
    format!("{:08x}", crc32(data))
}

#[derive(Clone, Debug)]
pub struct InlineImage {
    pub data: Vec<u8>,
    pub mime: &'static str,
    pub ext: &'static str,
    pub sha256: String,
}

pub struct FlattenedMediaChat {
    pub prompt: String,
    pub system: String,
    pub images: Vec<InlineImage>,
    /// 本轮最新消息中包含无法上传的图片（如外链 URL 或不支持格式），调用方不得静默吞图。
    pub has_unuploadable: bool,
}

fn image_ext(mime: &str) -> Option<(&'static str, &'static str)> {
    match mime.trim().to_ascii_lowercase().as_str() {
        "image/png" => Some(("image/png", "png")),
        "image/jpeg" | "image/jpg" => Some(("image/jpeg", "jpg")),
        "image/webp" => Some(("image/webp", "webp")),
        "image/gif" => Some(("image/gif", "gif")),
        _ => None,
    }
}

pub fn is_image_part(part: &Value) -> bool {
    let Some(obj) = part.as_object() else {
        return false;
    };
    matches!(
        obj.get("type").and_then(Value::as_str),
        Some("image_url" | "image" | "input_image")
    ) || obj.get("image_url").is_some_and(|v| !v.is_null())
}

fn decode_data_url(raw: &str) -> Option<InlineImage> {
    let rest = raw.trim().strip_prefix("data:")?;
    let (meta, b64) = rest.split_once(',')?;
    let mut segments = meta.split(';');
    let mime_raw = segments.next()?;
    if !segments.any(|seg| seg.trim().eq_ignore_ascii_case("base64")) {
        return None;
    }
    let (mime, ext) = image_ext(mime_raw)?;
    let compact: String = b64.chars().filter(|ch| !ch.is_ascii_whitespace()).collect();
    if compact.is_empty() || compact.len() > MAX_IMAGE_BYTES * 4 / 3 + 16 {
        return None;
    }
    let data = STANDARD.decode(compact.as_bytes()).ok()?;
    if data.is_empty() || data.len() > MAX_IMAGE_BYTES {
        return None;
    }
    let sha256 = util::digest(&data);
    Some(InlineImage {
        data,
        mime,
        ext,
        sha256,
    })
}

pub fn extract_inline_image(part: &Value) -> Option<InlineImage> {
    let obj = part.as_object()?;
    if let Some(url) = obj
        .get("image_url")
        .and_then(Value::as_str)
        .or_else(|| part.pointer("/image_url/url").and_then(Value::as_str))
        .or_else(|| obj.get("url").and_then(Value::as_str))
    {
        return decode_data_url(url);
    }
    // 兼容 Anthropic 风格 { type: "image", source: { type: "base64", media_type, data } }
    if let Some(source) = obj.get("source").and_then(Value::as_object) {
        if source.get("type").and_then(Value::as_str) == Some("base64") {
            let (mime, ext) = image_ext(source.get("media_type").and_then(Value::as_str)?)?;
            let raw = source.get("data").and_then(Value::as_str)?;
            let compact: String = raw.chars().filter(|ch| !ch.is_ascii_whitespace()).collect();
            if compact.is_empty() || compact.len() > MAX_IMAGE_BYTES * 4 / 3 + 16 {
                return None;
            }
            let data = STANDARD.decode(compact.as_bytes()).ok()?;
            if data.is_empty() || data.len() > MAX_IMAGE_BYTES {
                return None;
            }
            let sha256 = util::digest(&data);
            return Some(InlineImage {
                data,
                mime,
                ext,
                sha256,
            });
        }
    }
    None
}

fn part_text(part: &Value) -> &str {
    if let Some(s) = part.as_str() {
        return s;
    }
    let Some(obj) = part.as_object() else {
        return "";
    };
    let kind = obj.get("type").and_then(Value::as_str);
    if matches!(kind, Some("text" | "input_text" | "output_text"))
        || (kind.is_none() && obj.contains_key("text"))
    {
        return obj
            .get("text")
            .or_else(|| obj.get("content"))
            .and_then(Value::as_str)
            .unwrap_or("");
    }
    ""
}

fn role_of(msg: &Value) -> String {
    msg.get("role")
        .and_then(Value::as_str)
        .unwrap_or("user")
        .to_ascii_lowercase()
}

/// 读取 assistant 历史思考文本；`reasoning_content` 优先，空值时回退 `reasoning`。
pub(crate) fn assistant_reasoning(msg: &Value) -> Option<&str> {
    for key in ["reasoning_content", "reasoning"] {
        if let Some(text) = msg.get(key).and_then(Value::as_str) {
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                return Some(trimmed);
            }
        }
    }
    None
}

/// 按基础 prompt 字节数与窗口 token 估算可带入的历史 reasoning 预算。
fn history_reasoning_budget(base_total_bytes: usize, max_window_tokens: Option<i64>) -> usize {
    let window_bytes = max_window_tokens
        .filter(|tokens| *tokens > 0)
        .map(|tokens| usize::try_from(tokens).unwrap_or(usize::MAX).saturating_mul(2))
        .unwrap_or(super::v5::MAX_V5_PROMPT_BYTES);
    let ceiling = super::v5::MAX_V5_PROMPT_BYTES.min(window_bytes);
    let headroom = ceiling.saturating_sub(base_total_bytes.saturating_add(REASONING_BUDGET_MARGIN_BYTES));
    let proportional = base_total_bytes / 4;
    let desired = proportional.max(MIN_HISTORY_REASONING_BYTES);
    MAX_HISTORY_REASONING_BYTES.min(desired).min(headroom)
}

fn floor_char_boundary(text: &str, mut idx: usize) -> usize {
    if idx >= text.len() {
        return text.len();
    }
    while idx > 0 && !text.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}

fn ceil_char_boundary(text: &str, mut idx: usize) -> usize {
    if idx >= text.len() {
        return text.len();
    }
    while idx < text.len() && !text.is_char_boundary(idx) {
        idx += 1;
    }
    idx
}

/// 把单条 reasoning 截到 `limit` 字节内：保留头尾，中间用省略标记连接。
fn truncate_reasoning_text(text: &str, limit: usize) -> String {
    if text.len() <= limit {
        return text.to_string();
    }
    if limit == 0 {
        return String::new();
    }
    if limit <= REASONING_TRUNCATION_MARKER.len() + 2 {
        return text[..floor_char_boundary(text, limit)].to_string();
    }
    let avail = limit - REASONING_TRUNCATION_MARKER.len();
    let head_end = floor_char_boundary(text, avail / 2);
    let tail_target = avail - head_end;
    let tail_start = ceil_char_boundary(text, text.len().saturating_sub(tail_target));
    let mut out = String::with_capacity(limit);
    out.push_str(&text[..head_end]);
    out.push_str(REASONING_TRUNCATION_MARKER);
    out.push_str(&text[tail_start..]);
    out
}

/// 把历史 assistant reasoning 按预算从新到旧填入已渲染好的 assistant block。
pub(crate) fn apply_history_reasoning(
    blocks: &mut [String],
    system: &[String],
    candidates: Vec<(usize, String)>,
    max_window_tokens: Option<i64>,
) {
    if candidates.is_empty() {
        return;
    }
    let prompt_bytes = blocks.iter().map(String::len).sum::<usize>()
        + blocks.len().saturating_sub(1) * 2;
    let system_bytes = system.iter().map(String::len).sum::<usize>()
        + system.len().saturating_sub(1) * 2;
    let base_total = prompt_bytes
        .saturating_add(system_bytes)
        .saturating_add(if blocks.is_empty() || system.is_empty() { 0 } else { 2 });
    let mut budget = history_reasoning_budget(base_total, max_window_tokens);
    let label_cost = INTERNAL_REASONING_LABEL.len() + 2;
    for (idx, raw) in candidates.into_iter().rev().take(MAX_REASONING_TURNS) {
        if budget < REASONING_MIN_CHUNK_BYTES || budget <= label_cost {
            break;
        }
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let allowed = budget
            .saturating_sub(label_cost)
            .min(MAX_REASONING_TURN_BYTES);
        if allowed < REASONING_MIN_CHUNK_BYTES {
            break;
        }
        let text = truncate_reasoning_text(trimmed, allowed).replace(INTERNAL_REASONING_LABEL, "");
        if text.trim().is_empty() {
            break;
        }
        let cost = label_cost + text.len();
        let mut out = String::with_capacity(cost + blocks[idx].len() + 1);
        out.push_str(INTERNAL_REASONING_LABEL);
        out.push('\n');
        out.push_str(&text);
        out.push('\n');
        out.push_str(&blocks[idx]);
        blocks[idx] = out;
        budget = budget.saturating_sub(cost);
    }
}

/// 将 OpenAI 消息数组扁平化为单一文本、系统提示词与当前活跃轮次待上传图片清单。
///
/// 当 `sees = true` 时：
/// - 最近一次 assistant 之后（`asked..end`）及最近连续 user 段（`user_from..user_end`）中的内联图片
///   收集到 `images` 并用 `[Image #N]` 占位；
/// - 历史更早轮次的图片保留 `[历史图片（早前轮次已发过，本轮未重新附上）]` 不再上传；
/// - 若 `asked..end` 出现外链或无法解码的图片，置 `has_unuploadable = true`。
pub fn flatten_messages(messages: &[Value], sees: bool) -> Option<FlattenedMediaChat> {
    flatten_messages_inner(messages, sees, false, None)
}

/// 请求路径使用（v5 / v3 共用）：按 `max_window_tokens` 与基础 prompt 大小动态计算预算，
/// 把最近有限轮次的历史 assistant 思考带入拍平文本，避免跨请求丢失思考连续性。
pub fn flatten_messages_for_request(
    messages: &[Value],
    sees: bool,
    max_window_tokens: Option<i64>,
) -> Option<FlattenedMediaChat> {
    flatten_messages_inner(messages, sees, true, max_window_tokens)
}

fn flatten_messages_inner(
    messages: &[Value],
    sees: bool,
    include_reasoning: bool,
    max_window_tokens: Option<i64>,
) -> Option<FlattenedMediaChat> {
    let mut end = messages.len();
    while end > 0 && role_of(&messages[end - 1]) == "assistant" {
        end -= 1;
    }
    let mut asked = end;
    while asked > 0 && role_of(&messages[asked - 1]) != "assistant" {
        asked -= 1;
    }
    let mut user_end = end;
    while user_end > 0 && role_of(&messages[user_end - 1]) != "user" {
        user_end -= 1;
    }
    let mut user_from = user_end;
    while user_from > 0 && role_of(&messages[user_from - 1]) == "user" {
        user_from -= 1;
    }

    let mut call_names: HashMap<String, String> = HashMap::new();
    for msg in messages {
        for call in msg
            .get("tool_calls")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let id = call.get("id").and_then(Value::as_str).unwrap_or("");
            let name = call
                .pointer("/function/name")
                .or_else(|| call.pointer("/function_call/name"))
                .or_else(|| call.get("name"))
                .and_then(Value::as_str)
                .unwrap_or("");
            if !id.is_empty() && !name.is_empty() {
                call_names.insert(id.to_string(), name.to_string());
            }
        }
    }

    let mut images: Vec<InlineImage> = Vec::new();
    let mut has_unuploadable = false;
    let mut blocks: Vec<String> = Vec::new();
    let mut system: Vec<String> = Vec::new();
    let mut reasoning_candidates: Vec<(usize, String)> = Vec::new();

    for (at, msg) in messages.iter().enumerate() {
        if !msg.is_object() {
            continue;
        }
        let active = at >= asked || (at >= user_from && at < user_end);
        let text = render_content(
            msg.get("content"),
            sees,
            active,
            at >= asked,
            &mut images,
            &mut has_unuploadable,
        );
        match role_of(msg).as_str() {
            "system" | "developer" => {
                if !text.is_empty() {
                    system.push(text);
                }
            }
            "user" => {
                blocks.push(format!("User: {text}"));
            }
            "assistant" => {
                let mut out = if text.is_empty() {
                    "Assistant:".to_string()
                } else {
                    format!("Assistant: {text}")
                };
                for call in msg
                    .get("tool_calls")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                {
                    let fn_obj = call
                        .get("function")
                        .or_else(|| call.get("function_call"))
                        .unwrap_or(call);
                    let name = fn_obj
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .trim();
                    let id = call.get("id").and_then(Value::as_str).unwrap_or("");
                    let args = match fn_obj.get("arguments") {
                        Some(Value::String(s)) => s.clone(),
                        Some(v) if !v.is_null() => v.to_string(),
                        _ => String::new(),
                    };
                    out.push_str(&format!(
                        "\n[Assistant called tool {name} (call_id={id}) with arguments: {args}]"
                    ));
                }
                blocks.push(out);
                if include_reasoning {
                    if let Some(reasoning) = assistant_reasoning(msg) {
                        reasoning_candidates.push((blocks.len() - 1, reasoning.to_string()));
                    }
                }
            }
            "tool" | "function" => {
                let id = msg
                    .get("tool_call_id")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let name = msg
                    .get("name")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .or_else(|| call_names.get(id).cloned())
                    .unwrap_or_default();
                let name_part = if name.is_empty() {
                    String::new()
                } else {
                    format!(", name={name}")
                };
                blocks.push(format!("Tool result (call_id={id}{name_part}):\n{text}"));
            }
            other => {
                blocks.push(format!("{other}: {text}"));
            }
        }
    }

    if blocks.is_empty() {
        return None;
    }
    if include_reasoning {
        apply_history_reasoning(&mut blocks, &system, reasoning_candidates, max_window_tokens);
    }
    Some(FlattenedMediaChat {
        prompt: blocks.join("\n\n"),
        system: system.join("\n\n"),
        images,
        has_unuploadable,
    })
}

fn render_content(
    content: Option<&Value>,
    sees: bool,
    active: bool,
    in_latest_ask: bool,
    images: &mut Vec<InlineImage>,
    has_unuploadable: &mut bool,
) -> String {
    let Some(content) = content else {
        return String::new();
    };
    let parts: Vec<&Value> = match content {
        Value::Null => return String::new(),
        Value::String(s) => return s.trim().to_string(),
        Value::Array(arr) => arr.iter().collect(),
        other => vec![other],
    };
    let mut rendered = Vec::with_capacity(parts.len());
    for part in parts {
        if is_image_part(part) {
            if !sees {
                rendered.push(UNSEEN_IMAGE_PLACEHOLDER.to_string());
            } else if active {
                if let Some(img) = extract_inline_image(part) {
                    if images.len() < MAX_ACTIVE_IMAGES {
                        images.push(img);
                        rendered.push(format!("[Image #{}]", images.len()));
                    } else {
                        rendered.push(OLD_IMAGE_PLACEHOLDER.to_string());
                    }
                } else {
                    if in_latest_ask {
                        *has_unuploadable = true;
                    }
                    rendered.push(OLD_IMAGE_PLACEHOLDER.to_string());
                }
            } else {
                rendered.push(OLD_IMAGE_PLACEHOLDER.to_string());
            }
        } else {
            let text = part_text(part);
            if !text.is_empty() {
                rendered.push(text.to_string());
            }
        }
    }
    rendered.join("\n").trim().to_string()
}

fn cache_binding(secret: &Value) -> String {
    let uid = util::text(secret, &["uid"]);
    if !uid.is_empty() {
        return format!("uid:{uid}");
    }
    credentials::binding(secret)
}

fn load_image_cache(secret: &Value, now_ms: i64) -> HashMap<String, (String, i64)> {
    let mut map = HashMap::new();
    let Ok(state) = sdk::state::get(Scope::Account, CACHE_KEY, 1) else {
        return map;
    };
    if !state.compatible || state.value["binding"].as_str() != Some(cache_binding(secret).as_str()) {
        return map;
    }
    for entry in state.value["items"].as_array().into_iter().flatten() {
        let Some(hash) = entry["hash"].as_str().filter(|s| !s.is_empty()) else {
            continue;
        };
        let Some(id) = entry["id"].as_str().filter(|s| !s.is_empty()) else {
            continue;
        };
        let Some(at) = entry["at"].as_i64() else {
            continue;
        };
        if (0..CACHE_TTL_MS).contains(&now_ms.saturating_sub(at)) {
            map.insert(hash.to_string(), (id.to_string(), at));
        }
    }
    map
}

fn save_image_cache(secret: &Value, entries: &HashMap<String, (String, i64)>) {
    let Ok(old) = sdk::state::get(Scope::Account, CACHE_KEY, 1) else {
        return;
    };
    if !old.compatible {
        return;
    }
    let mut sorted: Vec<(&String, &(String, i64))> = entries.iter().collect();
    sorted.sort_by_key(|(_, (_, at))| std::cmp::Reverse(*at));
    sorted.truncate(CACHE_MAX_ENTRIES);
    let items: Vec<Value> = sorted
        .into_iter()
        .map(|(hash, (id, at))| json!({ "hash": hash, "id": id, "at": at }))
        .collect();
    let _ = sdk::state::compare_exchange(
        Scope::Account,
        CACHE_KEY,
        1,
        old.revision,
        json!({ "binding": cache_binding(secret), "items": items }),
        0,
    );
}

fn unwrap_upload_envelope(body: &Value) -> &Value {
    for key in ["Result", "result", "data", "Data"] {
        if let Some(inner) = body.get(key).filter(|v| v.is_object()) {
            if inner.get("store_infos").is_some()
                || inner.get("upload_hosts").is_some()
                || inner.get("success_oids").is_some()
                || inner.get("override_resource_id").is_some()
                || inner.get("overrideResourceId").is_some()
            {
                return inner;
            }
        }
    }
    body
}

fn first_upload_host(value: Option<&Value>) -> Option<String> {
    match value? {
        Value::String(s) => {
            let trimmed = s.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_string())
        }
        Value::Array(items) => items.iter().find_map(|item| match item {
            Value::String(s) => {
                let trimmed = s.trim();
                (!trimmed.is_empty()).then(|| trimmed.to_string())
            }
            Value::Object(map) => ["host", "url", "upload_host", "domain"]
                .iter()
                .find_map(|key| map.get(*key).and_then(Value::as_str))
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            _ => None,
        }),
        _ => None,
    }
}

fn find_override_id(value: &Value) -> Option<String> {
    match value {
        Value::Object(map) => {
            for key in ["override_resource_id", "overrideResourceId"] {
                if let Some(s) = map
                    .get(key)
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    return Some(s.to_string());
                }
            }
            for child in map.values() {
                if let Some(found) = find_override_id(child) {
                    return Some(found);
                }
            }
            None
        }
        Value::Array(items) => items.iter().find_map(find_override_id),
        _ => None,
    }
}

fn build_put_url(host_raw: &str, store_uri: &str) -> Result<String> {
    let uri = store_uri.trim();
    if uri.is_empty() || uri.bytes().any(|b| b.is_ascii_control()) {
        return Err(errors::image_upload_failed(502, "Trae 图片上传地址无效", None));
    }
    if uri.starts_with("https://") {
        let parsed = url::Url::parse(uri)
            .map_err(|_| errors::image_upload_failed(502, "Trae 图片上传地址无效", None))?;
        if parsed.scheme() != "https" || !parsed.username().is_empty() || parsed.password().is_some() {
            return Err(errors::image_upload_failed(502, "Trae 图片上传地址不安全", None));
        }
        return Ok(uri.to_string());
    }
    let trimmed_host = host_raw.trim().trim_end_matches('/');
    if trimmed_host.is_empty() || trimmed_host.bytes().any(|b| b.is_ascii_control()) {
        return Err(errors::image_upload_failed(502, "Trae 图片上传节点缺失", None));
    }
    let base = if trimmed_host.starts_with("https://") {
        trimmed_host.to_string()
    } else if trimmed_host.contains("://") {
        return Err(errors::image_upload_failed(502, "Trae 图片上传仅支持 HTTPS 节点", None));
    } else {
        format!("https://{trimmed_host}")
    };
    let parsed_base = url::Url::parse(&base)
        .map_err(|_| errors::image_upload_failed(502, "Trae 图片上传节点格式无效", None))?;
    if parsed_base.scheme() != "https"
        || parsed_base.host_str().is_none()
        || !parsed_base.username().is_empty()
        || parsed_base.password().is_some()
    {
        return Err(errors::image_upload_failed(502, "Trae 图片上传节点格式无效", None));
    }
    let clean_uri = uri.trim_start_matches('/');
    if clean_uri.is_empty()
        || clean_uri.contains('\\')
        || clean_uri.split('/').any(|seg| seg == ".." || seg == ".")
    {
        return Err(errors::image_upload_failed(502, "Trae 图片存储路径无效", None));
    }
    Ok(format!("{base}/{clean_uri}"))
}

fn map_upload_apply_transport(err: Error) -> Error {
    match err.code.as_deref() {
        Some("aborted" | "timeout") => errors::transport(err),
        Some("forbidden") => {
            errors::image_upload_failed(403, "Trae 图片上传接口未获插件授权", None)
        }
        _ => errors::image_upload_failed(502, "Trae 图片上传地址申请失败", None),
    }
}

fn map_upload_apply_read_error(status: u16, err: Error) -> Error {
    if matches!(
        err.code.as_deref(),
        Some("aborted" | "timeout" | "trae_session_expired")
    ) {
        return err;
    }
    errors::upload_apply_failed(status, &Value::Null)
}

fn map_upload_apply_response(status: u16, body: &Value) -> Error {
    let mapped = errors::upstream(status, body);
    if matches!(
        mapped.code.as_deref(),
        Some("aborted" | "timeout" | "trae_session_expired")
    ) {
        return mapped;
    }
    errors::upload_apply_failed(status, body)
}

fn map_upload_put_transport(err: Error) -> Error {
    match err.code.as_deref() {
        Some("aborted" | "timeout") => errors::transport(err),
        Some("forbidden") => {
            errors::image_upload_failed(403, "Trae 图片上传目标域名未获插件授权", None)
        }
        _ => errors::image_upload_failed(502, "Trae 图片直传失败", None),
    }
}

fn map_upload_put_status(put_status: u16) -> Error {
    let message = if (100..=599).contains(&put_status) {
        format!("Trae 图片直传失败（HTTP {put_status}）")
    } else {
        "Trae 图片直传失败".to_string()
    };
    errors::image_upload_failed(502, message, None)
}

fn post_upload_api(secret: &Value, path: &str, body: &Value, timeout_ms: u64) -> Result<Value> {
    let url = format!("{}{path}", endpoints::BILLING);
    let headers = agent_v3::v3_json_headers(secret)?;
    let response = http::open_timeout("POST", &url, headers, Some(body), timeout_ms)
        .map_err(map_upload_apply_transport)?;
    let status = response.status;
    let reply = client::read(response).map_err(|err| map_upload_apply_read_error(status, err))?;
    if !(200..300).contains(&status) || errors::failed(&reply.body) {
        return Err(map_upload_apply_response(status, &reply.body));
    }
    Ok(reply.body)
}

fn upload_one(secret: &Value, image: &InlineImage) -> Result<String> {
    let target = format!("{}.{}", util::uuid()?, image.ext);
    let meta = post_upload_api(
        secret,
        endpoints::UPLOAD_URL,
        &json!({ "targets": [target], "biz_type": "image" }),
        UPLOAD_META_TIMEOUT_MS,
    )?;
    let info = unwrap_upload_envelope(&meta);
    let store = info
        .get("store_infos")
        .and_then(Value::as_array)
        .and_then(|arr| arr.first())
        .filter(|v| v.is_object())
        .ok_or_else(|| {
            errors::image_upload_failed(502, "Trae 图片上传申请缺少存储信息", None)
        })?;
    let store_uri = util::text(store, &["store_uri", "storeUri"]);
    let auth = util::text(store, &["auth", "Authorization"]);
    let session_key = util::text(info, &["session_key", "sessionKey"]);
    let mut override_id = util::text(store, &["override_resource_id", "overrideResourceId"]);
    if override_id.is_empty() {
        override_id = find_override_id(info).unwrap_or_default();
    }
    let host = first_upload_host(
        info.get("upload_hosts")
            .or_else(|| info.get("uploadHosts")),
    )
    .unwrap_or_default();
    let put_url = build_put_url(&host, &store_uri)?;

    // 存储直传仅带本次签发的存储凭证与 CRC32，绝不发送用户账号令牌。
    let mut put_headers = serde_json::Map::with_capacity(3);
    if !auth.is_empty() {
        put_headers.insert("Authorization".to_string(), Value::String(auth));
    }
    put_headers.insert("Content-CRC32".to_string(), Value::String(crc32_hex(&image.data)));
    put_headers.insert("Content-Type".to_string(), Value::String(image.mime.to_string()));

    let put_resp = http::open_raw_timeout(
        "PUT",
        &put_url,
        Value::Object(put_headers),
        Some(&image.data),
        UPLOAD_PUT_TIMEOUT_MS,
    )
    .map_err(map_upload_put_transport)?;
    let put_status = put_resp.status;
    drop(put_resp);
    if !(200..300).contains(&put_status) {
        return Err(map_upload_put_status(put_status));
    }

    // 提交确认非致命：PUT 已落盘时，commit 失败不撤销已成功上传的图片。
    if !session_key.is_empty() {
        let commit_body = json!({
            "oids": [store_uri],
            "success_oids": [store_uri],
            "session_key": session_key,
            "biz_type": "image",
        });
        if let Ok(committed) = post_upload_api(
            secret,
            endpoints::UPLOAD_COMMIT,
            &commit_body,
            UPLOAD_COMMIT_TIMEOUT_MS,
        ) {
            if let Some(id) = find_override_id(&committed) {
                override_id = id;
            }
        }
    }

    if !override_id.is_empty() {
        Ok(override_id)
    } else {
        Ok(store_uri)
    }
}

/// 批量上传当前轮图片并返回 `sha256 -> image_id` 映射；优先复用 1 小时内已上传缓存。
pub fn upload_images(secret: &Value, images: &[InlineImage]) -> Result<HashMap<String, String>> {
    let mut out = HashMap::new();
    if images.is_empty() {
        return Ok(out);
    }
    let now_ms = util::now()?;
    let mut cache = load_image_cache(secret, now_ms);
    let mut dirty = false;

    for img in images {
        if out.contains_key(&img.sha256) {
            continue;
        }
        if let Some((cached_id, _)) = cache.get(&img.sha256) {
            out.insert(img.sha256.clone(), cached_id.clone());
            continue;
        }
        let uploaded_id = upload_one(secret, img)?;
        out.insert(img.sha256.clone(), uploaded_id.clone());
        cache.insert(img.sha256.clone(), (uploaded_id, now_ms));
        dirty = true;
    }

    if dirty {
        save_image_cache(secret, &cache);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    const PNG_1X1: &str = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==";

    #[test]
    fn crc32_matches_ieee_802_3_standard_vector() {
        assert_eq!(crc32_hex(b"123456789"), "cbf43926");
        assert_eq!(crc32_hex(b""), "00000000");
    }

    #[test]
    fn flattens_only_active_turn_images_and_marks_unuploadable_links() {
        let messages = vec![
            json!({ "role": "system", "content": "You are helpful." }),
            json!({
                "role": "user",
                "content": [
                    { "type": "text", "text": "older turn" },
                    { "type": "image_url", "image_url": { "url": PNG_1X1 } }
                ]
            }),
            json!({ "role": "assistant", "content": "seen older" }),
            json!({
                "role": "user",
                "content": [
                    { "type": "text", "text": "current screenshot" },
                    { "type": "image_url", "image_url": { "url": PNG_1X1 } }
                ]
            }),
            json!({
                "role": "assistant",
                "content": "",
                "tool_calls": [{ "id": "tc1", "function_call": { "name": "read", "arguments": "{}" } }]
            }),
            json!({ "role": "tool", "tool_call_id": "tc1", "content": "ok" }),
        ];

        let flat = flatten_messages(&messages, true).expect("flatten ok");
        assert_eq!(flat.system, "You are helpful.");
        assert!(!flat.has_unuploadable);
        // 旧轮图片不上传，保留历史占位；最新连续 user 段的图片在工具结果续轮中仍被保留上传。
        assert_eq!(flat.images.len(), 1);
        assert_eq!(flat.images[0].mime, "image/png");
        assert_eq!(flat.images[0].ext, "png");
        assert!(flat.prompt.contains(OLD_IMAGE_PLACEHOLDER));
        assert!(flat.prompt.contains("[Image #1]"));

        // 外链图片在最新一轮出现时必须标记 has_unuploadable，绝不静默丢图。
        let with_link = vec![json!({
            "role": "user",
            "content": [
                { "type": "text", "text": "look" },
                { "type": "image_url", "image_url": { "url": "https://example.com/a.png" } }
            ]
        })];
        let link_flat = flatten_messages(&with_link, true).expect("flatten link");
        assert!(link_flat.has_unuploadable);
        assert!(link_flat.images.is_empty());
    }

    #[test]
    fn build_put_url_validates_https_and_rejects_traversal() {
        assert_eq!(
            build_put_url("tos-cn-beijing.volces.com", "tos-cn-i-abc/img.png").unwrap(),
            "https://tos-cn-beijing.volces.com/tos-cn-i-abc/img.png"
        );
        assert_eq!(
            build_put_url("https://tos-d-x-hl.snssdk.com/", "/a/b.jpg").unwrap(),
            "https://tos-d-x-hl.snssdk.com/a/b.jpg"
        );
        assert!(build_put_url("http://insecure.example.com", "a.png").is_err());
        assert!(build_put_url("tos-cn-beijing.volces.com", "../secret").is_err());
        let bad = build_put_url("user:pass@tos-cn-beijing.volces.com", "a.png").unwrap_err();
        assert_eq!(bad.code.as_deref(), Some("trae_image_upload_failed"));
    }

    #[test]
    fn maps_apply_and_put_upload_errors_by_stage() {
        // 阶段 1 传输：保留 aborted / timeout，forbidden 提示接口未授权。
        assert_eq!(
            map_upload_apply_transport(Error::http(499, "cancel").with_code("aborted"))
                .code
                .as_deref(),
            Some("aborted")
        );
        assert_eq!(
            map_upload_apply_transport(Error::http(504, "timeout").with_code("timeout"))
                .code
                .as_deref(),
            Some("timeout")
        );
        let apply_forbidden =
            map_upload_apply_transport(Error::http(403, "denied").with_code("forbidden"));
        assert_eq!(apply_forbidden.status, Some(403));
        assert_eq!(apply_forbidden.code.as_deref(), Some("trae_image_upload_failed"));
        assert_eq!(apply_forbidden.message, "Trae 图片上传接口未获插件授权");

        // 阶段 1 响应：保留 trae_session_expired，403/4011 等转为 trae_image_upload_failed。
        assert_eq!(
            map_upload_apply_response(401, &json!({ "code": 1001 }))
                .code
                .as_deref(),
            Some("trae_session_expired")
        );
        let apply_4011 = map_upload_apply_response(
            403,
            &json!({ "code": 4011, "message": "access_rejected Bearer tok" }),
        );
        assert_eq!(apply_4011.status, Some(403));
        assert_eq!(apply_4011.code.as_deref(), Some("trae_image_upload_failed"));
        assert_eq!(apply_4011.upstream_code, Some(4011));
        assert_eq!(apply_4011.message, "Trae 图片上传地址申请失败（HTTP 403，业务码 4011）");

        let read_html = map_upload_apply_read_error(403, errors::upstream(403, &Value::Null));
        assert_eq!(read_html.status, Some(403));
        assert_eq!(read_html.code.as_deref(), Some("trae_image_upload_failed"));
        assert_eq!(read_html.message, "Trae 图片上传地址申请失败（HTTP 403）");

        // 阶段 2 直传：forbidden 明确提示目标域名未授权，timeout 保留，非 2xx 带 HTTP 码。
        let put_forbidden =
            map_upload_put_transport(Error::http(403, "denied").with_code("forbidden"));
        assert_eq!(put_forbidden.status, Some(403));
        assert_eq!(put_forbidden.code.as_deref(), Some("trae_image_upload_failed"));
        assert_eq!(put_forbidden.message, "Trae 图片上传目标域名未获插件授权");
        assert_eq!(
            map_upload_put_transport(Error::http(504, "slow").with_code("timeout"))
                .code
                .as_deref(),
            Some("timeout")
        );
        let put_503 = map_upload_put_status(503);
        assert_eq!(put_503.status, Some(502));
        assert_eq!(put_503.code.as_deref(), Some("trae_image_upload_failed"));
        assert_eq!(put_503.message, "Trae 图片直传失败（HTTP 503）");
    }

    #[test]
    fn assistant_reasoning_prefers_reasoning_content_and_ignores_blank() {
        let preferred = json!({"role":"assistant","content":"x","reasoning_content":" primary ","reasoning":"alt"});
        assert_eq!(assistant_reasoning(&preferred), Some("primary"));
        let fallback = json!({"role":"assistant","reasoning_content":"   ","reasoning":"alt"});
        assert_eq!(assistant_reasoning(&fallback), Some("alt"));
        let blank = json!({"role":"assistant","reasoning_content":"   "});
        assert_eq!(assistant_reasoning(&blank), None);
    }

    #[test]
    fn history_reasoning_budget_scales_and_never_exceeds_headroom() {
        assert_eq!(history_reasoning_budget(0, Some(1_000_000)), MIN_HISTORY_REASONING_BYTES);
        assert_eq!(history_reasoning_budget(1_000_000, Some(1_000_000)), 250_000);
        assert_eq!(history_reasoning_budget(1_950_000, Some(1_000_000)), 0);
        assert_eq!(history_reasoning_budget(4 * 1024 * 1024, None), MAX_HISTORY_REASONING_BYTES);
    }

    #[test]
    fn request_flatten_includes_history_reasoning_while_probe_path_does_not() {
        let messages = vec![
            json!({"role":"system","content":"sys"}),
            json!({"role":"user","content":"q0"}),
            json!({"role":"assistant","content":"answer0","reasoning_content":"THINK-ZERO","tool_calls":[{"id":"call_1","type":"function","function":{"name":"read","arguments":"{}"}}]}),
            json!({"role":"tool","tool_call_id":"call_1","content":"result"}),
            json!({"role":"assistant","content":"answer1","reasoning":"THINK-ONE-FALLBACK"}),
            json!({"role":"user","content":"q1"}),
        ];
        let flat = flatten_messages_for_request(&messages, false, Some(1_000_000)).unwrap();
        assert!(flat.prompt.contains("THINK-ZERO"));
        assert!(flat.prompt.contains("THINK-ONE-FALLBACK"));
        assert!(flat.prompt.contains("answer0"));
        assert!(flat.prompt.contains("[Assistant called tool read"));
        assert!(flat.prompt.contains(INTERNAL_REASONING_LABEL));
        let probe = flatten_messages(&messages, false).unwrap();
        assert!(!probe.prompt.contains("THINK-ZERO"));
        assert!(!probe.prompt.contains("THINK-ONE-FALLBACK"));
    }

    #[test]
    fn history_reasoning_truncates_per_turn_but_keeps_head_and_tail() {
        let mut long = String::from("HEAD-");
        long.push_str(&"x".repeat(MAX_REASONING_TURN_BYTES + 1024));
        long.push_str("--TAIL");
        let messages = vec![
            json!({"role":"user","content":"q"}),
            json!({"role":"assistant","content":"a","reasoning_content":long}),
            json!({"role":"user","content":"q2"}),
        ];
        let flat = flatten_messages_for_request(&messages, false, Some(1_000_000)).unwrap();
        assert!(flat.prompt.contains("HEAD-"));
        assert!(flat.prompt.contains("--TAIL"));
        assert!(flat.prompt.contains(REASONING_TRUNCATION_MARKER));
        assert!(!flat.prompt.contains(&"x".repeat(MAX_REASONING_TURN_BYTES)));
    }

    #[test]
    fn history_reasoning_keeps_only_recent_max_turns() {
        let mut messages = vec![json!({"role":"user","content":"start"})];
        for i in 0..(MAX_REASONING_TURNS + 3) {
            messages.push(json!({"role":"assistant","reasoning_content":format!("TURN-{i:02}-THINK")}));
            messages.push(json!({"role":"user","content":format!("u{i}")}));
        }
        let flat = flatten_messages_for_request(&messages, false, Some(1_000_000)).unwrap();
        let newest = MAX_REASONING_TURNS + 2;
        assert!(flat.prompt.contains(&format!("TURN-{newest:02}-THINK")));
        let oldest_kept = newest + 1 - MAX_REASONING_TURNS;
        assert!(flat.prompt.contains(&format!("TURN-{oldest_kept:02}-THINK")));
        for old in 0..oldest_kept {
            assert!(!flat.prompt.contains(&format!("TURN-{old:02}-THINK")));
        }
    }

    #[test]
    fn history_reasoning_strips_embedded_label() {
        let messages = vec![
            json!({"role":"user","content":"q"}),
            json!({"role":"assistant","content":"a","reasoning_content":format!("before {INTERNAL_REASONING_LABEL} after")}),
            json!({"role":"user","content":"q2"}),
        ];
        let flat = flatten_messages_for_request(&messages, false, Some(1_000_000)).unwrap();
        assert_eq!(flat.prompt.matches(INTERNAL_REASONING_LABEL).count(), 1);
        assert!(flat.prompt.contains("before  after"));
    }

}
