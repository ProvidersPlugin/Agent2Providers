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

/// 将 OpenAI 消息数组扁平化为单一文本、系统提示词与当前活跃轮次待上传图片清单。
///
/// 当 `sees = true` 时：
/// - 最近一次 assistant 之后（`asked..end`）及最近连续 user 段（`user_from..user_end`）中的内联图片
///   收集到 `images` 并用 `[Image #N]` 占位；
/// - 历史更早轮次的图片保留 `[历史图片（早前轮次已发过，本轮未重新附上）]` 不再上传；
/// - 若 `asked..end` 出现外链或无法解码的图片，置 `has_unuploadable = true`。
pub fn flatten_messages(messages: &[Value], sees: bool) -> Option<FlattenedMediaChat> {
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

fn push_host_candidate(out: &mut Vec<String>, seen: &mut Vec<String>, raw: &str) {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.bytes().any(|b| b.is_ascii_control()) {
        return;
    }
    let lowered = trimmed.trim_end_matches('/').to_ascii_lowercase();
    let key = lowered.strip_prefix("https://").unwrap_or(&lowered).to_string();
    if !key.is_empty() && !seen.contains(&key) {
        seen.push(key);
        out.push(trimmed.to_string());
    }
}

fn extract_host_from_map(map: &serde_json::Map<String, Value>) -> Option<&str> {
    ["host", "url", "upload_host", "domain"]
        .iter()
        .find_map(|key| map.get(*key).and_then(Value::as_str))
}

fn collect_upload_hosts(value: Option<&Value>) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = Vec::new();
    let Some(value) = value else {
        return out;
    };
    match value {
        Value::String(s) => push_host_candidate(&mut out, &mut seen, s),
        Value::Object(map) => {
            if let Some(s) = extract_host_from_map(map) {
                push_host_candidate(&mut out, &mut seen, s);
            }
        }
        Value::Array(items) => {
            for item in items {
                match item {
                    Value::String(s) => push_host_candidate(&mut out, &mut seen, s),
                    Value::Object(map) => {
                        if let Some(s) = extract_host_from_map(map) {
                            push_host_candidate(&mut out, &mut seen, s);
                        }
                    }
                    _ => {}
                }
            }
        }
        _ => {}
    }
    out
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

fn is_full_http_url(uri: &str) -> bool {
    let trimmed = uri.trim();
    trimmed
        .as_bytes()
        .get(..8)
        .is_some_and(|p| p.eq_ignore_ascii_case(b"https://"))
        || trimmed
            .as_bytes()
            .get(..7)
            .is_some_and(|p| p.eq_ignore_ascii_case(b"http://"))
}

fn build_put_url(host_raw: &str, store_uri: &str) -> Result<String> {
    let uri = store_uri.trim();
    if uri.is_empty() || uri.bytes().any(|b| b.is_ascii_control()) {
        return Err(errors::image_upload_failed(502, "Trae 图片上传地址无效", None));
    }
    if uri
        .as_bytes()
        .get(..8)
        .is_some_and(|p| p.eq_ignore_ascii_case(b"https://"))
    {
        let parsed = url::Url::parse(uri)
            .map_err(|_| errors::image_upload_failed(502, "Trae 图片上传地址无效", None))?;
        if parsed.scheme() != "https" || !parsed.username().is_empty() || parsed.password().is_some() {
            return Err(errors::image_upload_failed(502, "Trae 图片上传地址不安全", None));
        }
        return Ok(uri.to_string());
    }
    if uri
        .as_bytes()
        .get(..7)
        .is_some_and(|p| p.eq_ignore_ascii_case(b"http://"))
    {
        return Err(errors::image_upload_failed(502, "Trae 图片上传仅支持 HTTPS 节点", None));
    }
    let trimmed_host = host_raw.trim().trim_end_matches('/');
    if trimmed_host.is_empty() || trimmed_host.bytes().any(|b| b.is_ascii_control()) {
        return Err(errors::image_upload_failed(502, "Trae 图片上传节点缺失", None));
    }
    let base = if trimmed_host
        .as_bytes()
        .get(..8)
        .is_some_and(|p| p.eq_ignore_ascii_case(b"https://"))
    {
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

fn resolve_put_urls(hosts: &[String], store_uri: &str) -> Result<Vec<String>> {
    let uri = store_uri.trim();
    if is_full_http_url(uri) || hosts.is_empty() {
        return build_put_url("", uri).map(|url| vec![url]);
    }
    let mut urls = Vec::with_capacity(hosts.len());
    let mut first_err = None;
    for host in hosts {
        match build_put_url(host, uri) {
            Ok(url) => {
                if !urls.contains(&url) {
                    urls.push(url);
                }
            }
            Err(err) => {
                if first_err.is_none() {
                    first_err = Some(err);
                }
            }
        }
    }
    if !urls.is_empty() {
        Ok(urls)
    } else {
        Err(first_err
            .unwrap_or_else(|| errors::image_upload_failed(502, "Trae 图片上传节点缺失", None)))
    }
}

fn extract_safe_host(raw_url: &str) -> Option<String> {
    let parsed = url::Url::parse(raw_url).ok()?;
    let host = parsed.host_str()?.to_ascii_lowercase();
    errors::is_safe_host_token(&host).then_some(host)
}

fn is_private_ip_forbidden(err: &Error) -> bool {
    err.code.as_deref() == Some("forbidden")
        && (err.message.contains("解析到本机") || err.message.contains("私网"))
}

fn format_host_summary(hosts: &[String]) -> Option<String> {
    let mut unique: Vec<&str> = Vec::new();
    for host in hosts {
        if errors::is_safe_host_token(host) && !unique.contains(&host.as_str()) {
            unique.push(host.as_str());
            if unique.len() >= 3 {
                break;
            }
        }
    }
    (!unique.is_empty()).then(|| unique.join("、"))
}

fn map_upload_apply_transport(err: Error) -> Error {
    match err.code.as_deref() {
        Some("aborted" | "timeout") => errors::transport(err),
        Some("forbidden") => {
            errors::image_upload_failed(502, "Trae 图片上传接口未获插件授权", None)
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

fn map_upload_put_transport(err: Error, host: Option<&str>) -> Error {
    match err.code.as_deref() {
        Some("aborted" | "timeout") => errors::transport(err),
        Some("forbidden") => {
            let safe_host = host.filter(|h| errors::is_safe_host_token(h));
            let msg = if is_private_ip_forbidden(&err) {
                match safe_host {
                    Some(h) => format!("Trae 图片上传目标域名（{h}）解析到受限内网地址，已拦截直连"),
                    None => "Trae 图片上传目标域名解析到受限内网地址，已拦截直连".to_string(),
                }
            } else {
                match safe_host {
                    Some(h) => format!("Trae 图片上传目标域名（{h}）未获插件授权"),
                    None => "Trae 图片上传目标域名未获插件授权".to_string(),
                }
            };
            errors::image_upload_failed(502, msg, None)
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

fn upload_put_with_fallback<F>(put_urls: &[String], mut send_put: F) -> Result<()>
where
    F: FnMut(&str) -> Result<u16>,
{
    let mut origin_forbidden_hosts: Vec<String> = Vec::new();
    let mut private_forbidden_hosts: Vec<String> = Vec::new();
    let mut last_http_error: Option<Error> = None;
    let mut last_error: Option<Error> = None;

    for put_url in put_urls {
        match send_put(put_url) {
            Ok(status) if (200..300).contains(&status) => return Ok(()),
            Ok(status) => {
                last_http_error = Some(map_upload_put_status(status));
            }
            Err(err) if err.code.as_deref() == Some("aborted") => {
                return Err(errors::transport(err));
            }
            Err(err) => {
                let host = extract_safe_host(put_url);
                if err.code.as_deref() == Some("forbidden") {
                    if is_private_ip_forbidden(&err) {
                        if let Some(ref h) = host {
                            if !private_forbidden_hosts.contains(h) {
                                private_forbidden_hosts.push(h.clone());
                            }
                        }
                    } else if let Some(ref h) = host {
                        if !origin_forbidden_hosts.contains(h) {
                            origin_forbidden_hosts.push(h.clone());
                        }
                    }
                }
                last_error = Some(map_upload_put_transport(err, host.as_deref()));
            }
        }
    }

    if let Some(http_err) = last_http_error {
        return Err(http_err);
    }
    if let Some(summary) = format_host_summary(&origin_forbidden_hosts) {
        return Err(errors::image_upload_failed(
            502,
            format!("Trae 图片上传目标域名（{summary}）未获插件授权"),
            None,
        ));
    }
    if let Some(summary) = format_host_summary(&private_forbidden_hosts) {
        return Err(errors::image_upload_failed(
            502,
            format!("Trae 图片上传目标域名（{summary}）解析到受限内网地址，已拦截直连"),
            None,
        ));
    }
    Err(last_error.unwrap_or_else(|| errors::image_upload_failed(502, "Trae 图片直传失败", None)))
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
    let hosts = collect_upload_hosts(
        info.get("upload_hosts")
            .or_else(|| info.get("uploadHosts")),
    );
    let put_urls = resolve_put_urls(&hosts, &store_uri)?;

    // 存储直传仅带本次签发的存储凭证与 CRC32，绝不发送用户账号令牌。
    let mut put_headers = serde_json::Map::with_capacity(3);
    if !auth.is_empty() {
        put_headers.insert("Authorization".to_string(), Value::String(auth));
    }
    put_headers.insert("Content-CRC32".to_string(), Value::String(crc32_hex(&image.data)));
    put_headers.insert("Content-Type".to_string(), Value::String(image.mime.to_string()));
    let put_headers = Value::Object(put_headers);

    upload_put_with_fallback(&put_urls, |put_url| {
        let put_resp = http::open_raw_timeout(
            "PUT",
            put_url,
            put_headers.clone(),
            Some(&image.data),
            UPLOAD_PUT_TIMEOUT_MS,
        )?;
        let put_status = put_resp.status;
        drop(put_resp);
        Ok(put_status)
    })?;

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
#[path = "media_tests.rs"]
mod tests;
