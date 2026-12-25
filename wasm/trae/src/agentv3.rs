//! Trae CN agent-v3 任务通道（`POST /api/agent/v3/create_agent_task`）。
//!
//! Trae CN 自 2026-12-21 起对部分账号的 `llm_utils_chat` 一律回业务码 4011（同账号同设备换
//! 本通道即 200），所以 chat 在 `llm_utils_chat` 4011 后改问本通道：请求体 AES-256-GCM 封包
//! （`x-request-pin` / `x-requested-at`），SSE 的 thought/output/message/tool_call/token_usage/
//! turn_completion 事件译成现有 `events::Event` 交给 `stream::Output`。
//! 协议对照 @magpie-community/opencode-trae-auth（MIT）的 agentv3.mjs 与 trae2api-hub；
//! 图片上传未接：带图请求返回 None，仍由原通道处理。

use std::collections::{HashMap, HashSet};

use aes_gcm::aead::{Aead, Payload};
use aes_gcm::{Aes256Gcm, KeyInit, Nonce};
use base64::engine::general_purpose::STANDARD;
use base64::Engine;

use super::catalog::Route;
use super::{credentials, endpoints, errors, events::Event, stream::Output, util};
use agent2api_wasm_sdk::{http, json, Error, Result, Value};

const CREATE_TASK: &str = "/api/agent/v3/create_agent_task";
/// Trae CN 客户端 3.4.38 的版本号（任务通道按它封包/校验）。
const V3_VERSION: &str = "3.4.38";
const V3_CODE: &str = "20261124";
/// Trae CN 客户端自带的封包密钥（与 trae2api-hub / magpie 一致，来自客户端）。
const BASE_KEY: [u8; 32] = [
    0x61, 0x95, 0xf2, 0x4c, 0xa4, 0xd4, 0x30, 0xf8, 0xa4, 0x83, 0x3d, 0xe7, 0xdb, 0x8d, 0xac, 0x37,
    0xd1, 0x48, 0xa0, 0x84, 0xe7, 0x46, 0x4a, 0x35, 0x1f, 0xfa, 0x68, 0x58, 0x5c, 0x16, 0xb9, 0x55,
];

/// 封包：`key = BASE_KEY` 前 8 字节与随机 salt 异或；12 字节 nonce；AAD = unix 秒（`x-requested-at`）。
/// 返回 `(body_base64, pin_hex, at)`。
pub fn seal(plain: &str) -> Result<(String, String, String)> {
    let salt = util::random(8)?;
    let nonce = util::random(12)?;
    let at = (util::now()? / 1000).max(1);
    let (body, pin) = seal_with(plain, &salt, &nonce, at)?;
    Ok((body, pin, at.to_string()))
}

/// 固定 salt / nonce / at 的封包本体（单测用同一向量与 magpie 的 seal 对拍）。
fn seal_with(plain: &str, salt: &[u8], nonce: &[u8], at: i64) -> Result<(String, String)> {
    if salt.len() != 8 || nonce.len() != 12 {
        return Err(Error::http(500, "Trae 封包随机数长度无效"));
    }
    let mut key = BASE_KEY;
    for (index, byte) in salt.iter().enumerate() {
        key[index] ^= byte;
    }
    let cipher =
        Aes256Gcm::new_from_slice(&key).map_err(|_| Error::http(500, "Trae 封包密钥无效"))?;
    let aad = at.to_string();
    let ciphertext = cipher
        .encrypt(
            Nonce::from_slice(nonce),
            Payload {
                msg: plain.as_bytes(),
                aad: aad.as_bytes(),
            },
        )
        .map_err(|_| Error::http(500, "Trae 请求封包失败"))?;
    let mut buffer = Vec::with_capacity(nonce.len() + ciphertext.len());
    buffer.extend_from_slice(nonce);
    buffer.extend_from_slice(&ciphertext);
    Ok((STANDARD.encode(&buffer), util::hex(salt)))
}

/// 任务通道请求头：比 `llm_utils_chat` 多 pin / at / trace 一族与 v3 客户端版本。
pub fn headers(secret: &Value, pin: &str, at: &str, at_ms: i64) -> Result<Value> {
    let token = credentials::token(secret)?;
    let request = util::uuid()?;
    let trace = util::random_hex(16)?;
    let span = util::random_hex(8)?;
    let mut header = json!({
        "accept": "text/event-stream",
        "content-type": "application/json",
        "user-agent": "TraeClient/TTNet",
        "authorization": format!("Cloud-IDE-JWT {token}"),
        "x-cloudide-token": token,
        "x-ide-token": token,
        "x-app-id": endpoints::APP_ID,
        "app-version": V3_VERSION,
        "x-app-version": V3_VERSION,
        "x-ide-version": V3_VERSION,
        "x-ide-version-code": V3_CODE,
        "x-app-version-code": V3_CODE,
        "x-ide-version-type": "stable",
        "x-plugin-channel": "stable_cn",
        "package-type": "stable_cn",
        "x-device-type": "windows",
        "x-device-cpu": "Intel",
        "x-os-version": "Windows 11 Pro",
        "x-device-brand": "All Series",
        "request-traffic-type": "prod",
        "x-user-region": "CN",
        "x-harness": "1",
        "x-bridge-transport": "aha",
        "x-agent-host-type": "0",
        "x-lgw-req-sdk-type": "3",
        "x-custom-trace-id": trace,
        "traceparent": format!("00-{trace}-{span}-01"),
        "x-flow-traceparent": format!("04-{trace}-{span}-01"),
        "x-request-id": format!("req_{request}"),
        "x-trae-request-id": request,
        "x-request-pin": pin,
        "x-requested-at": at,
        "x-requested-at-ms": at_ms.to_string(),
    });
    for (field, name) in [
        ("uid", "x-uid"),
        ("machineId", "x-machine-id"),
        ("deviceId", "x-device-id"),
    ] {
        let value = util::header(&util::text(secret, &[field]), 480)?;
        if !value.is_empty() {
            header[name] = json!(value);
        }
    }
    Ok(header)
}

fn content_text(content: &Value) -> (String, bool) {
    let mut has_image = false;
    let mut parts: Vec<String> = Vec::new();
    match content {
        Value::String(text) => parts.push(text.clone()),
        Value::Array(items) => {
            for part in items {
                match part {
                    Value::String(text) => parts.push(text.clone()),
                    Value::Object(_) => {
                        let kind = part["type"].as_str().unwrap_or("");
                        if matches!(kind, "image_url" | "input_image") {
                            has_image = true;
                        } else if let Some(text) = part["text"].as_str() {
                            parts.push(text.to_string());
                        } else if let Some(text) = part["content"].as_str() {
                            parts.push(text.to_string());
                        }
                    }
                    _ => {}
                }
            }
        }
        _ => {}
    }
    (parts.join("\n").trim().to_string(), has_image)
}

/// 对话压成任务通道的一条 prompt（system 另放 `raw_rules`）。`None` 表示没有可发内容或带图。
fn flatten(messages: &[Value]) -> Option<(String, String)> {
    let mut blocks: Vec<String> = Vec::new();
    let mut system: Vec<String> = Vec::new();
    let mut names: HashMap<String, String> = HashMap::new();
    for message in messages {
        if !message.is_object() {
            continue;
        }
        let role = message["role"]
            .as_str()
            .unwrap_or("user")
            .to_ascii_lowercase();
        let (text, has_image) = content_text(&message["content"]);
        if has_image {
            return None;
        }
        match role.as_str() {
            "system" | "developer" => {
                if !text.is_empty() {
                    system.push(text);
                }
            }
            "assistant" => {
                let mut out = if text.is_empty() {
                    "Assistant:".to_string()
                } else {
                    format!("Assistant: {text}")
                };
                for call in message["tool_calls"].as_array().into_iter().flatten() {
                    let function = call.get("function").unwrap_or(&call["function_call"]);
                    let name = function["name"].as_str().unwrap_or("").trim().to_string();
                    let id = call["id"].as_str().unwrap_or("");
                    if !name.is_empty() && !id.is_empty() {
                        names.insert(id.to_string(), name.clone());
                    }
                    let arguments = function["arguments"].as_str().unwrap_or("");
                    out.push_str(&format!(
                        "\n[Assistant called tool {name} (call_id={id}) with arguments: {arguments}]"
                    ));
                }
                blocks.push(out);
            }
            "user" => blocks.push(format!("User: {text}")),
            "tool" | "function" => {
                let id = message["tool_call_id"].as_str().unwrap_or("");
                let name = message["name"]
                    .as_str()
                    .or_else(|| names.get(id).map(String::as_str))
                    .unwrap_or("")
                    .trim()
                    .to_string();
                let named = if name.is_empty() {
                    String::new()
                } else {
                    format!(", name={name}")
                };
                blocks.push(format!("Tool result (call_id={id}{named}):\n{text}"));
            }
            _ => blocks.push(format!("{role}: {text}")),
        }
    }
    if blocks.is_empty() {
        return None;
    }
    Some((blocks.join("\n\n"), system.join("\n\n")))
}

struct Tools {
    list: Vec<Value>,
    names: Value,
    declared: HashSet<String>,
}

fn tools_of(body: &Value) -> Tools {
    let mut tools: Vec<Value> = Vec::new();
    let mut names: Vec<String> = Vec::new();
    let mut declared: HashSet<String> = HashSet::new();
    let choice = body.get("tool_choice");
    let only = match choice {
        Some(Value::String(text)) if text == "none" => String::new(),
        Some(Value::String(text)) if !matches!(text.as_str(), "auto" | "required" | "any" | "") => {
            text.clone()
        }
        Some(Value::Object(choice)) => choice
            .get("function")
            .and_then(|function| function.get("name"))
            .or_else(|| choice.get("name"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        _ => String::new(),
    };
    let none = matches!(choice, Some(Value::String(text)) if text == "none");
    if !none {
        for tool in body["tools"].as_array().into_iter().flatten() {
            let function = tool.get("function").unwrap_or(tool);
            let name = function["name"].as_str().unwrap_or("").trim().to_string();
            if name.is_empty() || !declared.insert(name.clone()) {
                continue;
            }
            if !only.is_empty() && name != only {
                continue;
            }
            let description = function["description"].as_str().unwrap_or("");
            let schema = match function.get("parameters") {
                Some(Value::String(text)) => text.clone(),
                Some(value) => value.to_string(),
                None => "{\"type\":\"object\",\"properties\":{}}".to_string(),
            };
            tools.push(json!({
                "name": name,
                "full_label": format!("client_{name}"),
                "description": description,
                "input_schema": schema,
            }));
            names.push(name);
        }
    }
    if tools.is_empty() {
        declared.clear();
        return Tools {
            list: Vec::new(),
            names: json!({}),
            declared,
        };
    }
    let list = vec![json!({
        "server_name": "client",
        "defer_loading_server_name": "client",
        "tools": tools,
    })];
    let names_value = json!({ "client": names });
    Tools {
        list,
        names: names_value,
        declared,
    }
}

fn tool_note(names: &[String]) -> String {
    if names.is_empty() {
        return String::new();
    }
    format!(
        "Available tools: {}.\nOnly these can be run in this conversation. Call one through run_mcp, with server_name \"client\" and tool_name exactly as written here. A call to any other name fails, even if an earlier turn made one.",
        names.join(", ")
    )
}

fn day_parts(now_ms: i64) -> (String, String) {
    let seconds = now_ms / 1000 + 8 * 3600;
    let days = seconds.div_euclid(86400);
    let z = days + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { year + 1 } else { year };
    let weekdays = [
        "Sunday",
        "Monday",
        "Tuesday",
        "Wednesday",
        "Thursday",
        "Friday",
        "Saturday",
    ];
    let weekday = weekdays[(days + 4).rem_euclid(7) as usize];
    (
        format!("{year:04}-{month:02}-{day:02}"),
        format!("{year:04}{month:02}{day:02} 00:00:00, {weekday}"),
    )
}

fn variables(secret: &Value, model: &str, prompt: &str, system: &str, now_ms: i64) -> Value {
    let (date, stamp) = day_parts(now_ms);
    let uid = util::text(secret, &["uid"]);
    let device_id = util::text(secret, &["deviceId"]);
    let unique_user_id = if device_id.is_empty() {
        uid.clone()
    } else {
        device_id
    };
    let custom_agent_prompt = if system.is_empty() {
        Value::Null
    } else {
        json!(system)
    };
    let mut out = serde_json::Map::new();
    for part in [
        json!({
        "agent_name": "Agent", "agent_type": "solo_agent", "is_solo_mode": true, "is_in_chat_mode": false,
        "is_in_plan_v2": true, "finish_tool_name": "finish", "response_can_be_text": true,
        "native_function_call": true, "is_auto_mode": false, "powered_by": model, "date": date,
        "current_time": stamp, "user_timezone": "Asia/Shanghai", "workspace_folder": "",
        "workspace_folders": "", "workspace_rule": "", "global_rule": "", "left_turns": null,
        "enable_multi_agent_reader": false, "sub_agents": null, "parent_agent_instruction": null,
        "user_auto_run_prompt": null, "custom_agent_prompt": custom_agent_prompt, "system_type": "Windows",
        "locale": "zh-cn", "language_settings": "zh-cn", "environment_context": "",
        }),
        json!({
        "os_version": "Windows 11 Pro", "available_commands": null, "actived_environments": "",
        "supported_environments": "", "init_env_enabled": "true", "has_terminal_info": true,
        "max_terminals_count": 5, "available_terminals_count": 0,
        "available_terminals": "<available_terminal>\nNo available terminals. Running command will automatically create a new terminal.\n</available_terminal>",
        "terminal_shell_type": "powershell7+", "memory_info": null, "project_chat_memory_folder": "",
        "chat_memory_folder": "", "project_id_for_chat_memory": "", "enable_chat_memory_with_history": false,
        "enable_todo_list": true, "empty_todo_list": true, "current_filename": "", "brand": "Trae",
        "hash_workspace": false, "hash_code": 0, "hash_file": 0, "hash_folder": 0, "is_command": false,
        }),
        json!({
        "identifier": "", "is_inline_chat": false, "badge_clickable": true, "workspace_path": "",
        "file_path": null, "is_workspace_folder_changed": false, "is_worktree": false, "home_dir": "",
        "unique_user_id": unique_user_id, "workspace_id": "", "user_data_dir": "", "skills_dir": null,
        "vm_session_base_dir": null, "work_dir": null, "upload_dir": null, "design_libraries_dir": null,
        "enable_terminal_tool": null, "enable_plan_mode": null, "language": "", "raw_input": prompt,
        "input": prompt, "doc_type": "", "sandbox_mode_enabled": "true", "sandbox_filesystem_config": "",
        "sandbox_network_config": null, "ralph_loop_context": null, "is_scheduled_task": null,
        }),
    ] {
        if let Some(fields) = part.as_object() {
            for (key, value) in fields {
                out.insert(key.clone(), value.clone());
            }
        }
    }
    Value::Object(out)
}

/// 任务通道请求体（`create_agent_task`）。`None` 表示这轮带图或没有可发内容，不改走本通道。
pub fn task_body(prepared: &Value, route: &Route, session: &str, secret: &Value) -> Option<Value> {
    let messages = prepared.get("messages")?.as_array()?;
    let (prompt, system) = flatten(messages)?;
    let tools = tools_of(prepared);
    let names: Vec<String> = tools
        .names
        .get("client")
        .and_then(Value::as_array)
        .map(|list| {
            list.iter()
                .filter_map(|value| value.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    let note = tool_note(&names);
    let prompt = if note.is_empty() {
        prompt
    } else {
        format!("{prompt}\n\n{note}")
    };
    let token = credentials::token(secret).ok()?;
    let now = util::now().ok()?;
    let model = route.config_name.as_str();
    let query = json!([{ "type": "text", "data": { "content": prompt } }]).to_string();
    let user_input = json!({
        "id": util::random_hex(12).ok()?,
        "messages": [{ "type": "text", "text_content": prompt }],
        "query": query,
    });
    let render_variables = variables(secret, model, &prompt, &system, now);
    let raw_rules = if system.is_empty() {
        json!([])
    } else {
        json!([{ "file_path": "SYSTEM_INSTRUCTIONS.md", "content": system, "rule_type": "always_apply" }])
    };
    let mut body = json!({
        "agent_id": null,
        "tunnel_id": null,
        "is_custom_model": false,
        "provider": "",
        "conversation_id": session,
        "session_id": util::random_hex(12).ok()?,
        "user_id": util::text(secret, &["uid"]),
        "device_id": util::text(secret, &["deviceId"]),
        "ide_version": V3_VERSION,
        "plugin_channel": "stable_cn",
        "agent_type": "solo_agent",
        "function": "solo_agent",
        "config_name": model,
        "model_name": model,
        "config_source": 1,
        "agent_version": "v3",
        "mode_type": 2,
        "is_solo_mode": true,
        "session_type": "side_chat",
        "permission_profile_id": "auto_approval",
        "extra": { "auth_token": token, "user_scope": "marscode" },
        "query": query,
        "user_input": user_input,
        "history_id_list": [],
        "missing_history": null,
        "available_tool_list": [],
        "mcp_tool_list": tools.list,
        "mcp_tool_name": tools.names,
        "render_context": { "variables": render_variables.to_string(), "references": {} },
        "request_seq": 1,
        "queue_id": null,
        "custom_agent_list": [],
        "custom_subagent_info": {},
        "extra_config": {
            "disable_parallel_agent": true, "enable_todo_list": true, "enable_core_memory": false,
            "enable_ask_user_question_tool_user_config": true, "enable_init_command_user_config": false,
            "enable_chat_memory_user_config": false, "enable_cloud_memory_client_config": false,
            "disable_exit_plan_mode_tool": true, "visible_session_ids": null, "hooks_configured": false,
        },
        "skill_list": [],
        "skill_list_changed": false,
        "access_type": 0,
        "is_remote_req": false,
        "mcp_folder_base_path": "",
        "enable_decouple_model_extra_config": true,
        "history_message_limit": 600,
        "raw_rules": raw_rules,
    });
    if let Some(effort) = prepared.get("reasoning_effort").and_then(Value::as_str) {
        if !effort.is_empty() {
            body["reasoning_effort_level"] = json!(effort);
        }
    }
    Some(body)
}

struct Call {
    key: String,
    id: String,
    name: String,
    pieces: Vec<String>,
}

/// 工具参数分片合并：字符串值要么是「到目前为止的整段」要么是「一段」，其它值整块覆盖。
fn merge_args(pieces: &[String]) -> Value {
    let mut order: Vec<String> = Vec::new();
    let mut values: HashMap<String, (String, Value, bool)> = HashMap::new();
    for piece in pieces {
        let parsed: Value = match serde_json::from_str(piece) {
            Ok(value) => value,
            Err(_) => continue,
        };
        let Some(object) = parsed.as_object() else {
            continue;
        };
        for (key, value) in object {
            let entry = values.entry(key.clone()).or_insert_with(|| {
                order.push(key.clone());
                (String::new(), Value::Null, false)
            });
            if let Some(text) = value.as_str() {
                if text.is_empty() {
                    continue;
                }
                entry.2 = true;
                entry.0 = if !entry.0.is_empty() && text.starts_with(&entry.0) {
                    text.to_string()
                } else {
                    entry.0.clone() + text
                };
            } else {
                entry.1 = value.clone();
            }
        }
    }
    let mut out = serde_json::Map::new();
    for key in order {
        if let Some((text, raw, is_string)) = values.remove(&key) {
            if is_string {
                out.insert(key, Value::String(text));
            } else if !raw.is_null() {
                out.insert(key, raw);
            }
        }
    }
    Value::Object(out)
}

/// `run_mcp` 调用还原为真实工具名与参数（`client_` 前缀读回声明过的名字）。
fn unwrap_call(name: &str, args: &Value, declared: &HashSet<String>) -> (String, Value) {
    if name != "run_mcp" {
        return (
            name.to_string(),
            if args.is_object() {
                args.clone()
            } else {
                json!({})
            },
        );
    }
    let inner = args["tool_name"]
        .as_str()
        .or_else(|| args["name"].as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    if inner.is_empty() {
        return (name.to_string(), args.clone());
    }
    let inner = if !declared.contains(&inner)
        && inner.starts_with("client_")
        && declared.contains(&inner[7..])
    {
        inner[7..].to_string()
    } else {
        inner
    };
    let arguments = match args.get("args").or_else(|| args.get("arguments")) {
        Some(Value::String(text)) => {
            serde_json::from_str::<Value>(text).unwrap_or_else(|_| json!({ "arguments": text }))
        }
        Some(value) => value.clone(),
        None => json!({}),
    };
    let arguments = if arguments.is_object() {
        arguments
    } else {
        json!({})
    };
    (inner, arguments)
}

/// 任务通道 SSE 解码器（保留 event 名与多行 data）。
#[derive(Default)]
struct SseDecoder {
    line: Vec<u8>,
    event: String,
    data: String,
    skip_lf: bool,
    bytes: usize,
}

impl SseDecoder {
    fn end_line(&mut self, out: &mut Vec<(String, String)>) {
        let bytes = std::mem::take(&mut self.line);
        let line = String::from_utf8_lossy(&bytes);
        if line.is_empty() {
            if !self.event.is_empty() || !self.data.is_empty() {
                out.push((
                    std::mem::take(&mut self.event),
                    std::mem::take(&mut self.data),
                ));
            }
            self.bytes = 0;
        } else if let Some(event) = line.strip_prefix("event:") {
            self.event = event.trim().to_string();
        } else if let Some(data) = line.strip_prefix("data:") {
            if !self.data.is_empty() {
                self.data.push('\n');
            }
            self.data.push_str(data.strip_prefix(' ').unwrap_or(data));
        }
    }

    fn push(&mut self, input: &[u8]) -> Vec<(String, String)> {
        let mut out = Vec::new();
        for byte in input {
            if self.skip_lf {
                self.skip_lf = false;
                if *byte == b'\n' {
                    continue;
                }
            }
            self.bytes = self.bytes.saturating_add(1);
            if self.bytes > 1024 * 1024 {
                self.line.clear();
                self.event.clear();
                self.data.clear();
                self.bytes = 0;
                break;
            }
            if matches!(*byte, b'\r' | b'\n') {
                self.end_line(&mut out);
                self.skip_lf = *byte == b'\r';
            } else {
                self.line.push(*byte);
            }
        }
        out
    }

    fn finish(&mut self) -> Vec<(String, String)> {
        let mut out = Vec::new();
        if !self.line.is_empty() {
            self.end_line(&mut out);
        }
        self.end_line(&mut out);
        out
    }
}

fn finish_reason(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "max_tokens" | "max_output_tokens" | "max_length" | "length" => "length".into(),
        "content_filter" | "sensitive" | "safety" => "content_filter".into(),
        "tool_calls" | "function_call" => "tool_calls".into(),
        _ => "stop".into(),
    }
}

fn consume(
    mut response: http::Response,
    output: &mut Output,
    declared: &HashSet<String>,
) -> Result<()> {
    let mut decoder = SseDecoder::default();
    let mut calls: Vec<Call> = Vec::new();
    let mut done = false;
    let mut finish = String::new();
    let mut completed: Option<bool> = None;
    loop {
        let bytes = match response.read() {
            Ok(Some(bytes)) => bytes,
            Ok(None) => {
                for (event, data) in decoder.finish() {
                    handle(
                        &event,
                        &data,
                        output,
                        &mut calls,
                        &mut done,
                        &mut finish,
                        &mut completed,
                    )?;
                }
                break;
            }
            Err(error) => {
                output.fail(errors::transport(error))?;
                return output.end();
            }
        };
        for (event, data) in decoder.push(&bytes) {
            handle(
                &event,
                &data,
                output,
                &mut calls,
                &mut done,
                &mut finish,
                &mut completed,
            )?;
            if output.terminal {
                return output.end();
            }
        }
    }
    if !done {
        output.fail(
            Error::http(
                502,
                "Trae agent task 未到 turn_completion 即结束，回答可能不完整",
            )
            .with_code("trae_missing_terminal"),
        )?;
        return output.end();
    }
    let mut tool_calls = Vec::new();
    for call in &calls {
        if call.name.is_empty() {
            continue;
        }
        let merged = merge_args(&call.pieces);
        let (name, arguments) = unwrap_call(&call.name, &merged, declared);
        let id = if call.id.is_empty() {
            format!("call_{}", util::random_hex(12)?)
        } else {
            call.id.clone()
        };
        tool_calls.push(json!({
            "id": id,
            "type": "function",
            "function": { "name": name, "arguments": arguments.to_string() },
        }));
    }
    let has_tools = !tool_calls.is_empty();
    if has_tools {
        output.apply(Event::Output {
            text: String::new(),
            reasoning: String::new(),
            tools: Some(Value::Array(tool_calls)),
        })?;
    }
    if !has_tools && !output.started && completed == Some(false) {
        output.fail(Error::http(502, "Trae agent task 未完成这一轮就结束了"))?;
        return output.end();
    }
    let reason = if has_tools {
        "tool_calls".to_string()
    } else if finish.is_empty() {
        "stop".to_string()
    } else {
        finish
    };
    output.apply(Event::Done {
        reason,
        usage: None,
    })?;
    output.end()
}

#[allow(clippy::too_many_arguments)]
fn handle(
    event: &str,
    data: &str,
    output: &mut Output,
    calls: &mut Vec<Call>,
    done: &mut bool,
    finish: &mut String,
    completed: &mut Option<bool>,
) -> Result<()> {
    let name = event.trim().to_ascii_lowercase();
    let data = data.trim();
    if data.is_empty() {
        return Ok(());
    }
    let value: Value = match serde_json::from_str(data) {
        Ok(value) => value,
        Err(_) if name == "error" => {
            output.fail(errors::upstream(200, &json!({ "message": data })))?;
            return Ok(());
        }
        Err(_) => return Ok(()),
    };
    match name.as_str() {
        "error" => {
            output.fail(errors::upstream(200, &value))?;
        }
        "thought" => {
            let reasoning = util::text(&value, &["reasoning_content", "reasoning"]);
            let text = util::text(&value, &["thought"]);
            if !reasoning.is_empty() || !text.is_empty() {
                output.apply(Event::Output {
                    text,
                    reasoning,
                    tools: None,
                })?;
            }
        }
        "output" | "message" | "delta" | "content" | "text" | "answer" => {
            let reasoning = util::text(&value, &["reasoning_content", "reasoning"]);
            let text = util::text(&value, &["response", "content"]);
            if !reasoning.is_empty() || !text.is_empty() {
                output.apply(Event::Output {
                    text,
                    reasoning,
                    tools: None,
                })?;
            }
        }
        "tool_call" => {
            let id = util::text(&value, &["toolcall_id", "tool_call_id", "toolCallId"]);
            let tool = util::text(&value, &["tool_name", "name"]);
            if id.is_empty() && tool.is_empty() {
                return Ok(());
            }
            let piece = match value.get("arguments").or_else(|| value.get("args")) {
                Some(Value::String(text)) => text.clone(),
                Some(value) if !value.is_null() => value.to_string(),
                _ => String::new(),
            };
            let key = if id.is_empty() {
                format!("name:{tool}")
            } else {
                id.clone()
            };
            if let Some(call) = calls.iter_mut().find(|call| call.key == key) {
                if call.name.is_empty() {
                    call.name = tool;
                }
                if !piece.is_empty() {
                    call.pieces.push(piece);
                }
            } else {
                calls.push(Call {
                    key,
                    id,
                    name: tool,
                    pieces: if piece.is_empty() {
                        Vec::new()
                    } else {
                        vec![piece]
                    },
                });
            }
        }
        "token_usage" => {
            let usage = value.get("usage").cloned().unwrap_or(value);
            output.apply(Event::Usage(usage))?;
        }
        "turn_completion" | "done" | "chat_done" => {
            *done = true;
            if let Some(flag) = value.get("task_completion").and_then(Value::as_bool) {
                *completed = Some(flag);
            }
            let raw = util::text(&value, &["finish_reason", "stop_reason"]);
            *finish = finish_reason(&raw);
        }
        _ => {}
    }
    Ok(())
}

/// `llm_utils_chat` 4011 后的备用通道。`Err((true, _))` 表示已向客户端输出过内容、不可再重试。
pub fn attempt(
    secret: &Value,
    route: &Route,
    prepared: &Value,
    session: &str,
    shown: &str,
) -> std::result::Result<(), (bool, Error)> {
    let Some(body) = task_body(prepared, route, session, secret) else {
        return Err((
            false,
            Error::http(502, "Trae agent task 无法承载本次请求")
                .with_code("trae_agent_v3_unavailable"),
        ));
    };
    let plain = body.to_string();
    let (sealed, pin, at) = seal(&plain).map_err(|error| (false, error))?;
    let at_ms = util::now().map_err(|error| (false, error))?;
    let request_headers = headers(secret, &pin, &at, at_ms).map_err(|error| (false, error))?;
    let url = format!("{}{}", endpoints::AGENT_V3, CREATE_TASK);
    let response = http::open_raw("POST", &url, request_headers, Some(sealed.as_bytes()))
        .map_err(|error| (false, errors::transport(error)))?;
    let status = response.status;
    let json_response = response.headers["content-type"]
        .as_str()
        .unwrap_or("")
        .contains("application/json");
    let mut output = Output::new(shown).map_err(|error| (false, error))?;
    if !(200..300).contains(&status) || json_response {
        let bytes = response.bytes(65536).unwrap_or_default();
        let text = String::from_utf8_lossy(&bytes);
        let snippet: String = text.chars().take(300).collect();
        return Err((
            false,
            Error::http(502, format!("v3 HTTP {status}: {snippet}")),
        ));
    }
    let declared: HashSet<String> = tools_of(prepared).declared;
    let result = consume(response, &mut output, &declared);
    match result {
        Err(error) => {
            let started = output.started;
            let _ = output.fail(error.clone());
            let _ = output.end();
            Err((started, error))
        }
        other => other.map_err(|error| (output.started, error)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seal_matches_magpie_reference_vector() {
        // magpie agentv3.mjs 的 seal('{"a":1}', { salt: 0011223344556677, nonce: 00112233445566778899aabb, at: 1700000000 })
        let salt = [0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77];
        let nonce = [
            0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xaa, 0xbb,
        ];
        let (body, pin) = seal_with("{\"a\":1}", &salt, &nonce, 1700000000).unwrap();
        assert_eq!(pin, "0011223344556677");
        assert_eq!(body, "ABEiM0RVZneImaq7E/HsRB2s6kQWL1AE8PqZJNTIqtbQx8M=");
    }

    #[test]
    fn flatten_builds_prompt_with_tool_calls() {
        let messages = json!([
            { "role": "system", "content": [{ "type": "text", "text": "be brief" }] },
            { "role": "user", "content": [{ "type": "text", "text": "hi" }] },
            { "role": "assistant", "content": [{ "type": "text", "text": "ok" }],
              "tool_calls": [{ "id": "c1", "type": "function", "function": { "name": "read", "arguments": "{\"path\":\"a\"}" } }] },
            { "role": "tool", "tool_call_id": "c1", "content": [{ "type": "text", "text": "done" }] }
        ]);
        let (prompt, system) = flatten(messages.as_array().unwrap()).unwrap();
        assert_eq!(system, "be brief");
        assert!(prompt.contains("User: hi"));
        assert!(prompt.contains("[Assistant called tool read (call_id=c1)"));
        assert!(prompt.contains("Tool result (call_id=c1, name=read):\ndone"));
    }

    #[test]
    fn merge_args_concatenates_pieces_and_unwraps_run_mcp() {
        let merged = merge_args(&[
            "{\"tool_name\":\"client_read\",\"args\":{\"pa".to_string(),
            "{\"tool_name\":\"client_read\",\"args\":{\"path\":\"a\"}}".to_string(),
        ]);
        assert_eq!(merged["tool_name"], "client_read");
        assert_eq!(merged["args"]["path"], "a");
        let declared: HashSet<String> = ["read".to_string()].into_iter().collect();
        let (name, args) = unwrap_call("run_mcp", &merged, &declared);
        assert_eq!(name, "read");
        assert_eq!(args["path"], "a");
    }
}
