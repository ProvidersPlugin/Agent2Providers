//! Trae CN Agent v5 通道请求构造（POST https://api5-normal.mchost.guru/api/agent/v5/generate）。
//!
//! 负责：
//! - Trae CN 3.4.44（20261222）官方 v5 加密请求头（复用 `agent_v3_crypto::seal`）；
//! - 隐藏模型别名映射（`Doubao_1_6` / `doubao-for-auto` → `Doubao-Seed-Code`）；
//! - 区分普通 `__dev`（`mode_type = 0`）与 `-max`（`mode_type = 2`）档位，不静默裁掉对话历史；
//! - 客户端工具延迟加载协议封装（`ToolSearch` → `DeferExecuteTool`）与两步调用规则追加；
//! - 本轮已上传图片 `image_id` 注入。

use std::collections::{HashMap, HashSet};

use agent2api_wasm_sdk::{json, Error, Result, Value};

use super::{
    agent_v3,
    agent_v3_crypto::SealedBody,
    agent_v3_tools::OfferedTool,
    catalog::Route,
    credentials, endpoints, headers, media,
    payload::Prepared,
    util,
};

const TEMPLATE_JSON: &str = include_str!("v5_template.json");
/// 单次 v5 请求文本硬保护上限（8 MiB，远超 100 万 token 上下文所需字节，防止 3x 嵌套模板 + 加密撑爆 128 MiB WASM 线性内存）。
pub(crate) const MAX_V5_PROMPT_BYTES: usize = 8 * 1024 * 1024;
/// 触发主动携带 `after_compaction: true` 的明文输入字节阈值（约 480k tokens 偏保守估算），
/// 避免超长上下文在服务端 ~532k 处触发压缩拦截或返回 4026。
const COMPACTION_NUDGE_PROMPT_BYTES: usize = 960 * 1024;
/// Trae CN Agent v5 通道（`solo_agent` 路由）自 2026-12-29 晚起校验
/// `run_context.capabilities.available_tool_list` 至少包含 10 项（实测 9 项返回 `403 / 4011 [U002]`，
/// 10 项返回 200）。使用无副作用占位槽凑足 16 项，服务端按内置工具表过滤后不会暴露给模型。
const V5_MIN_AVAILABLE_TOOL_SLOTS: usize = 16;

fn v5_available_tool_list(has_tools: bool) -> Value {
    let mut list: Vec<String> = Vec::with_capacity(V5_MIN_AVAILABLE_TOOL_SLOTS);
    if has_tools {
        list.push("ToolSearch".to_string());
        list.push("DeferExecuteTool".to_string());
    }
    let mut idx = 1usize;
    while list.len() < V5_MIN_AVAILABLE_TOOL_SLOTS {
        list.push(format!("tool_slot_{idx:02}"));
        idx += 1;
    }
    json!(list)
}

pub struct V5ContinuationContext {
    pub turn: Value,
    pub turn_context: Value,
    pub options: Value,
    pub render_state: Value,
    pub biz_context: Value,
    pub compaction_capabilities: Value,
    pub after_compaction: bool,
}

pub struct V5Request {
    pub body: Value,
    pub user_message_id: String,
    pub offered: Vec<OfferedTool>,
    pub declared: HashSet<String>,
    pub continuation: V5ContinuationContext,
}

pub fn resolve_v5_model(route: &Route) -> &str {
    let raw = route.config_name.trim();
    match raw {
        "Doubao_1_6" | "doubao-for-auto" => "Doubao-Seed-Code",
        other => other,
    }
}

/// 判断当前路由是否应开启 v5 Max 档位（`run_context.agent.mode_type = 2`）。
/// 显式 `__max` 物理模型名或带 `max_window` 的合成 `-max` 路由返回 `true`；
/// 显式 `__dev`（如原名带 `-max` 的 `qwen3-max__dev`）返回 `false`；
/// 兼容上游原生 `-max` 分组（无 `__dev`/`__max` 后缀）。
pub fn is_max_route(route: &Route) -> bool {
    if let Some(model_name) = route.model_name.as_deref().map(str::trim) {
        if model_name.ends_with("__max") {
            return true;
        }
        if model_name.ends_with("__dev") {
            return false;
        }
    }
    route.max_window.is_some()
        || route
            .config_name
            .trim()
            .to_ascii_lowercase()
            .ends_with("-max")
}

pub fn v5_reasoning_level(asked: Option<&str>, route: &Route) -> &'static str {
    let resolved = asked
        .and_then(|value| route.reasoning_effort(value))
        .or(asked)
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    match resolved.as_str() {
        "max" | "xhigh" | "extra_high" | "extra-high" => "extra_high",
        "low" | "light" | "minimal" => "light",
        _ => "high",
    }
}

pub fn should_set_after_compaction(max_mode: bool, prompt_bytes: usize) -> bool {
    max_mode || prompt_bytes >= COMPACTION_NUDGE_PROMPT_BYTES
}

fn build_v5_headers_inner(
    token: &str,
    device_id: &str,
    machine_id: &str,
    os_family: &str,
    trace: &str,
    span: &str,
    req_id: &str,
    trae_req_id: &str,
    sealed: &SealedBody,
) -> Value {
    let platform = if os_family == "mac" { "mac" } else { "windows" };
    let (os_version, cpu) = if platform == "mac" {
        ("macOS", "Apple")
    } else {
        ("Windows 11 Pro", "Intel")
    };
    let span6 = &span[..span.len().min(6)];
    let mut map = serde_json::Map::with_capacity(42);
    for (k, v) in [
        ("content-type", "application/json"),
        ("accept", "*/*"),
        ("user-agent", "TraeClient/TTNet"),
        ("x-ide-token", token),
        ("app-version", endpoints::V5_CLIENT_VERSION),
        ("package-type", "stable_cn"),
        ("x-app-id", endpoints::APP_ID),
        ("x-app-version", endpoints::V5_CLIENT_VERSION),
        ("x-app-version-code", endpoints::V5_CLIENT_VERSION_CODE),
        ("x-ide-version", endpoints::V5_CLIENT_VERSION),
        ("x-ide-version-code", endpoints::V5_CLIENT_VERSION_CODE),
        ("x-ide-version-type", "stable"),
        ("x-device-id", device_id),
        ("x-device-brand", "All Series"),
        ("x-device-cpu", cpu),
        ("x-device-type", platform),
        ("x-machine-id", machine_id),
        ("x-os-version", os_version),
        ("x-user-region", "CN"),
        ("x-harness", "1"),
        ("x-bridge-transport", "aha"),
        ("x-agent-host-type", "0"),
        ("x-lgw-req-sdk-type", "3"),
        ("x-trae-exec-review-capability", "exec_review_v1"),
        ("x-custom-trace-id", trace),
        ("x-request-id", req_id),
        ("x-trae-request-id", trae_req_id),
        ("x-lscbd-aid", "787976"),
        ("x-ss-dp", "787976"),
        ("x-lscbd-platform", platform),
        ("x-ahanet-timeout", "86400"),
        ("referer", "https://trae-api-cn.mchost.guru/api/agent/v5/generate"),
        ("x-request-pin", sealed.pin.as_str()),
        ("x-requested-at", sealed.at.as_str()),
        ("x-requested-at-ms", sealed.at_ms.as_str()),
    ] {
        map.insert(k.to_string(), Value::String(v.to_string()));
    }
    map.insert(
        "authorization".to_string(),
        Value::String(format!("Cloud-IDE-JWT {token}")),
    );
    map.insert(
        "traceparent".to_string(),
        Value::String(format!("00-{trace}-{span}-01")),
    );
    map.insert(
        "x-flow-traceparent".to_string(),
        Value::String(format!("04-{trace}-{span}-01")),
    );
    map.insert(
        "x-tt-trace-id".to_string(),
        Value::String(format!("00-{trace}{span}-{trace}{span6}-01")),
    );
    Value::Object(map)
}

pub fn v5_headers(secret: &Value, sealed: &SealedBody) -> Result<Value> {
    let token = credentials::token(secret)?;
    let trace = util::random_hex(16)?;
    let span = util::random_hex(8)?;
    let req_id = format!("req_{}", util::uuid()?);
    let trae_req_id = format!("req_{}", util::random_hex(12)?);
    let os_family = headers::platform()?;
    let device_id = util::header(&util::text(secret, &["deviceId"]), 480)?;
    let machine_id = util::header(&util::text(secret, &["machineId"]), 480)?;
    Ok(build_v5_headers_inner(
        &token,
        &device_id,
        &machine_id,
        os_family,
        &trace,
        &span,
        &req_id,
        &trae_req_id,
        sealed,
    ))
}

fn plain_prompt(messages: &[Value], max_window_tokens: Option<i64>) -> String {
    let mut blocks: Vec<String> = Vec::new();
    let mut reasoning: Vec<(usize, String)> = Vec::new();
    for msg in messages {
        let Some(obj) = msg.as_object() else {
            continue;
        };
        let role = obj
            .get("role")
            .and_then(Value::as_str)
            .unwrap_or("user")
            .to_ascii_lowercase();
        let text = extract_plain_text(obj.get("content"));
        let trimmed = text.trim();
        let thought = media::assistant_reasoning(msg);
        if trimmed.is_empty() && thought.is_none() {
            continue;
        }
        if matches!(role.as_str(), "system" | "developer") {
            if !trimmed.is_empty() {
                blocks.push(trimmed.to_string());
            }
        } else if role == "assistant" {
            blocks.push(if trimmed.is_empty() {
                "Assistant:".to_string()
            } else {
                format!("Assistant: {trimmed}")
            });
            if let Some(thought) = thought {
                reasoning.push((blocks.len() - 1, thought.to_string()));
            }
        } else if !trimmed.is_empty() {
            blocks.push(format!("User: {trimmed}"));
        }
    }
    media::apply_history_reasoning(&mut blocks, &[], reasoning, max_window_tokens);
    blocks.join("\n\n")
}

fn extract_plain_text(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(arr)) => arr
            .iter()
            .map(|item| extract_plain_text(Some(item)))
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join("\n"),
        Some(Value::Object(map)) => map
            .get("text")
            .or_else(|| map.get("content"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        Some(_) => String::new(),
    }
}

struct ReadV5 {
    system: String,
    prompt: String,
    image_ids: Vec<String>,
    has_unuploadable: bool,
}

impl ReadV5 {
    fn whole(&self) -> String {
        if self.system.is_empty() {
            self.prompt.clone()
        } else if self.prompt.is_empty() {
            self.system.clone()
        } else {
            format!("{}\n\n{}", self.system, self.prompt)
        }
    }
}

fn read_v5(
    messages: &[Value],
    sees: bool,
    uploaded_images: &HashMap<String, String>,
    max_window_tokens: Option<i64>,
) -> ReadV5 {
    if let Some(flat) = media::flatten_messages_for_request(messages, sees, max_window_tokens) {
        if flat.has_unuploadable {
            return ReadV5 {
                system: flat.system,
                prompt: flat.prompt,
                image_ids: Vec::new(),
                has_unuploadable: true,
            };
        }
        let mut ids = Vec::with_capacity(flat.images.len());
        let mut all_present = true;
        for img in &flat.images {
            if let Some(id) = uploaded_images.get(&img.sha256) {
                ids.push(id.clone());
            } else {
                all_present = false;
                break;
            }
        }
        if all_present {
            return ReadV5 {
                system: flat.system,
                prompt: flat.prompt,
                image_ids: ids,
                has_unuploadable: false,
            };
        }
        return ReadV5 {
            system: flat.system,
            prompt: flat.prompt,
            image_ids: Vec::new(),
            has_unuploadable: true,
        };
    }
    ReadV5 {
        system: String::new(),
        prompt: plain_prompt(messages, max_window_tokens),
        image_ids: Vec::new(),
        has_unuploadable: false,
    }
}

/// 声明了工具时追加至 prompt 末尾的两步工具调用协议说明，避免模型模仿历史记录直接发裸工具名被 v5 拒绝。
pub fn tool_rule_text(offered: &[OfferedTool]) -> String {
    let Some(first) = offered.first() else {
        return String::new();
    };
    let name = if first.name.trim().is_empty() {
        "ToolName"
    } else {
        first.name.trim()
    };
    let first_prop = match &first.parameters {
        Value::Object(map) => map
            .get("properties")
            .and_then(Value::as_object)
            .and_then(|props| props.keys().next())
            .cloned(),
        Value::String(raw) => serde_json::from_str::<Value>(raw)
            .ok()
            .and_then(|v| {
                v.get("properties")
                    .and_then(Value::as_object)
                    .and_then(|props| props.keys().next().cloned())
            }),
        _ => None,
    };
    let params = match first_prop {
        Some(prop) => format!("{{\"{prop}\":\"...\"}}"),
        None => "{...}".to_string(),
    };
    format!(
        "\n\n[Tool use in this session]\n\
The tools of this session are loaded on demand: to use any tool you call ToolSearch first and then DeferExecuteTool, in exactly this form:\n\
1. ToolSearch({{\"tool_names\":[\"<ToolName>\"]}})\n\
2. DeferExecuteTool({{\"toolName\":\"<ToolName>\",\"params\":{{<arguments of the tool>}}}})\n\
Example: for the tool named {name}, call ToolSearch({{\"tool_names\":[\"{name}\"]}}) and then DeferExecuteTool({{\"toolName\":\"{name}\",\"params\":{params}}}).\n\
Every tool call goes through ToolSearch first and then DeferExecuteTool, even when the conversation above shows earlier tool calls in another form. Never write a tool call as plain text, and never end your turn with only a description of what you intend to do. If the task needs a tool, finish this turn with the DeferExecuteTool call."
    )
}

/// 构造 `POST /api/agent/v5/generate` 明文请求体与续轮上下文。
pub fn build_v5_request(
    prepared: &Prepared,
    secret: &Value,
    route: &Route,
    uploaded_images: &HashMap<String, String>,
) -> Result<Option<V5Request>> {
    let cfg = resolve_v5_model(route);
    if cfg.is_empty() {
        return Ok(None);
    }
    let offered = agent_v3::offered_tools(prepared.tools(), prepared.tool_choice());
    let declared: HashSet<String> = prepared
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
        .collect();

    let sees = route.supports_images != Some(false);
    let fitted = read_v5(prepared.messages(), sees, uploaded_images, route.max_window);
    if fitted.has_unuploadable {
        return Ok(None);
    }
    let base_prompt = fitted.whole();
    if base_prompt.trim().is_empty() {
        return Ok(None);
    }
    let prompt = if offered.is_empty() {
        base_prompt
    } else {
        format!("{base_prompt}{}", tool_rule_text(&offered))
    };
    if prompt.len() > MAX_V5_PROMPT_BYTES {
        return Err(Error::http(
            413,
            "Trae 请求超出单次输入长度上限，请压缩上下文后重试",
        )
        .with_code("trae_input_too_large"));
    }

    let mut body: Value = serde_json::from_str(TEMPLATE_JSON)
        .map_err(|_| Error::http(500, "Trae v5 请求模板解析失败"))?;

    let umid = util::random_hex(12)?;
    let conv_id = util::uuid()?.replace('-', "");
    let run_id = format!("arun_{}", util::random_hex(10)?);
    let turn = json!({
        "user_message_id": umid,
        "conversation_id": conv_id,
        "agent_run_id": run_id,
    });
    body["turn"] = turn.clone();

    let fn_name = if !offered.is_empty() && route.function.trim().is_empty() {
        "solo_agent"
    } else {
        route.function.trim()
    };
    let max_mode = is_max_route(route);
    let after_compaction = should_set_after_compaction(max_mode, prompt.len());
    if after_compaction {
        body["after_compaction"] = json!(true);
    }
    if let Some(agent) = body.pointer_mut("/run_context/agent").and_then(Value::as_object_mut) {
        agent.insert("model_name".to_string(), json!(cfg));
        agent.insert("config_name".to_string(), json!(cfg));
        agent.insert("mode_type".to_string(), json!(if max_mode { 2 } else { 0 }));
        if !fn_name.is_empty() {
            agent.insert("agent_type".to_string(), json!(fn_name));
            agent.insert("agent_id".to_string(), json!(fn_name));
            agent.insert("function".to_string(), json!(fn_name));
            agent.insert(
                "agent_name".to_string(),
                json!(if matches!(fn_name, "solo_agent" | "solo_agent_remote") {
                    "Agent"
                } else {
                    fn_name
                }),
            );
        }
    }

    let effort_level = v5_reasoning_level(prepared.asked_effort(), route);
    body["options"]["reasoning_effort_level"] = json!(effort_level);

    let mut user_msgs = vec![json!({ "type": "text", "text_content": prompt })];
    for id in &fitted.image_ids {
        user_msgs.push(json!({ "type": "image", "image_id": id }));
    }
    body["input"]["user_message"]["messages"] = Value::Array(user_msgs);
    body["history_id_list"] = json!([]);

    let now_ms = util::now()?;
    let (date, stamp) = agent_v3::beijing_day(now_ms);
    let os_family = headers::platform()?;
    let (system_type, os_version, shell) = if os_family == "mac" {
        ("macOS", "macOS", "zsh")
    } else {
        ("Windows", "Windows 11 Pro", "powershell5")
    };
    let unique_user_id = {
        let dev = util::text(secret, &["deviceId"]);
        if dev.is_empty() {
            util::text(secret, &["uid"])
        } else {
            dev
        }
    };
    if let Some(rc) = body
        .pointer_mut("/run_context/base_render_context/render_context")
        .and_then(Value::as_object_mut)
    {
        let mut vars: Value = rc
            .get("variables")
            .and_then(Value::as_str)
            .and_then(|s| serde_json::from_str(s).ok())
            .unwrap_or_else(|| json!({}));
        if let Some(v) = vars.as_object_mut() {
            v.insert("input".into(), json!(prompt));
            v.insert("raw_input".into(), json!(prompt));
            v.insert("date".into(), json!(date));
            v.insert("current_time".into(), json!(stamp));
            v.insert("unique_user_id".into(), json!(unique_user_id));
            v.insert("system_type".into(), json!(system_type));
            v.insert("os_version".into(), json!(os_version));
            v.insert("terminal_shell_type".into(), json!(shell));
            v.insert(
                "external_memory_context".into(),
                json!(json!({
                    "schemaVersion": 1,
                    "requestId": umid,
                    "settingsRevision": 0,
                    "enabled": false,
                    "status": "disabled",
                    "text": ""
                })
                .to_string()),
            );
            if !fn_name.is_empty() {
                v.insert("agent_type".into(), json!(fn_name));
            }
        }
        rc.insert("variables".into(), json!(vars.to_string()));
    }

    if let Some(cap) = body
        .pointer_mut("/run_context/capabilities")
        .and_then(Value::as_object_mut)
    {
        if !offered.is_empty() {
            let names: Vec<&str> = offered.iter().map(|t| t.name.as_str()).collect();
            let tools_json: Vec<Value> = offered
                .iter()
                .map(|t| {
                    let schema = match &t.parameters {
                        Value::String(s) => s.clone(),
                        other => other.to_string(),
                    };
                    json!({
                        "name": t.name,
                        "label": Value::Null,
                        "full_label": t.name,
                        "description": t.description,
                        "input_schema": schema,
                    })
                })
                .collect();
            cap.insert(
                "available_tool_list".into(),
                v5_available_tool_list(true),
            );
            cap.insert("mcp_tool_names".into(), json!({ "client": names }));
            cap.insert(
                "mcp_tools".into(),
                json!([{
                    "server_name": "client",
                    "server_label": Value::Null,
                    "description": Value::Null,
                    "defer_loading_server_name": "client",
                    "tools": tools_json,
                }]),
            );
        } else {
            cap.insert(
                "available_tool_list".into(),
                v5_available_tool_list(false),
            );
            cap.insert("mcp_tool_names".into(), json!({}));
            cap.insert("mcp_tools".into(), json!([]));
        }
    }

    let continuation = V5ContinuationContext {
        turn,
        turn_context: body["turn_context"].clone(),
        options: body["options"].clone(),
        render_state: body["render_state"].clone(),
        biz_context: body["biz_context"].clone(),
        compaction_capabilities: body["compaction_capabilities"].clone(),
        after_compaction,
    };

    Ok(Some(V5Request {
        body,
        user_message_id: umid,
        offered,
        declared,
        continuation,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_v3_crypto::seal_with;

    #[test]
    fn v5_headers_match_3444_shape_without_helios_medusa() {
        let sealed = seal_with(
            b"{}",
            [1, 2, 3, 4, 5, 6, 7, 8],
            [0; 12],
            1_766_724_000,
            1_766_724_000_123,
        );
        let h = build_v5_headers_inner(
            "tok-1",
            "123456789012345",
            &"a".repeat(64),
            "windows",
            "0123456789abcdef0123456789abcdef",
            "0123456789abcdef",
            "req_uuid",
            "req_abcd",
            &sealed,
        );
        assert_eq!(h["x-app-version"], json!("3.4.44"));
        assert_eq!(h["x-app-version-code"], json!("20261222"));
        assert_eq!(h["x-trae-exec-review-capability"], json!("exec_review_v1"));
        assert_eq!(h["x-request-pin"], json!("0102030405060708"));
        assert_eq!(h["x-device-type"], json!("windows"));
        assert_eq!(h["x-lscbd-platform"], json!("windows"));
        assert_eq!(h["x-os-version"], json!("Windows 11 Pro"));
        assert!(h.get("x-helios").is_none());
        assert!(h.get("x-medusa").is_none());

        // Linux / 未知宿主平台归一为合法 Windows 桌面标识，mac 保持 macOS。
        let linux_h = build_v5_headers_inner(
            "tok-1",
            "123456789012345",
            &"a".repeat(64),
            "linux",
            "0123456789abcdef0123456789abcdef",
            "0123456789abcdef",
            "req_uuid",
            "req_abcd",
            &sealed,
        );
        assert_eq!(linux_h["x-device-type"], json!("windows"));
        assert_eq!(linux_h["x-lscbd-platform"], json!("windows"));
        assert_eq!(linux_h["x-os-version"], json!("Windows 11 Pro"));
        assert_eq!(linux_h["x-device-cpu"], json!("Intel"));

        let mac_h = build_v5_headers_inner(
            "tok-1",
            "123456789012345",
            &"a".repeat(64),
            "mac",
            "0123456789abcdef0123456789abcdef",
            "0123456789abcdef",
            "req_uuid",
            "req_abcd",
            &sealed,
        );
        assert_eq!(mac_h["x-device-type"], json!("mac"));
        assert_eq!(mac_h["x-lscbd-platform"], json!("mac"));
        assert_eq!(mac_h["x-os-version"], json!("macOS"));
        assert_eq!(mac_h["x-device-cpu"], json!("Apple"));

        assert!(should_set_after_compaction(true, 10));
        assert!(!should_set_after_compaction(false, COMPACTION_NUDGE_PROMPT_BYTES - 1));
        assert!(should_set_after_compaction(false, COMPACTION_NUDGE_PROMPT_BYTES));
    }

    #[test]
    fn preserves_long_conversation_without_silent_middle_truncation() {
        let dense = r#"{"k":1234567890,"v":"abcdefghij"},"#.repeat(8_000);
        let mut messages = vec![json!({ "role": "user", "content": "marker-start" })];
        for i in 0..6 {
            messages.push(json!({
                "role": if i % 2 == 1 { "assistant" } else { "user" },
                "content": format!("marker-mid-{i} {dense}")
            }));
        }
        messages.push(json!({ "role": "user", "content": "marker-end" }));

        let full = read_v5(&messages, true, &HashMap::new(), Some(1_000_000));
        let whole = full.whole();
        assert!(whole.contains("marker-start"));
        for i in 0..6 {
            assert!(whole.contains(&format!("marker-mid-{i}")));
        }
        assert!(whole.contains("marker-end"));
    }

    #[test]
    fn detects_max_routes_without_misclassifying_native_dev_max_names() {
        let make = |cfg: &str, model_name: Option<&str>, max_window: Option<i64>| Route {
            config_name: cfg.into(),
            function: "chat_v3".into(),
            model_name: model_name.map(str::to_string),
            max_tokens: Some(16_000),
            max_window,
            supports_images: Some(false),
            reasoning: vec![],
            ide_client: false,
        };
        assert!(is_max_route(&make(
            "deepseek-v4.1-flash-1214",
            Some("deepseek-v4.1-flash-1214__max"),
            Some(1_000_000),
        )));
        assert!(!is_max_route(&make(
            "deepseek-v4.1-flash-1214",
            Some("deepseek-v4.1-flash-1214__dev"),
            None,
        )));
        assert!(!is_max_route(&make(
            "qwen3-max",
            Some("qwen3-max__dev"),
            None,
        )));
        assert!(is_max_route(&make("custom-native-max", None, None)));
    }

    #[test]
    fn appends_two_step_tool_rule_and_maps_aliases_and_efforts() {
        let offered = vec![OfferedTool {
            name: "bash".into(),
            description: "run shell".into(),
            parameters: json!({ "type": "object", "properties": { "command": { "type": "string" } } }),
        }];
        let rule = tool_rule_text(&offered);
        assert!(rule.contains("ToolSearch({\"tool_names\":[\"bash\"]})"));
        assert!(rule.contains("DeferExecuteTool({\"toolName\":\"bash\",\"params\":{\"command\":\"...\"}})"));

        let alias_route = Route {
            config_name: "Doubao_1_6".into(),
            function: "solo_agent".into(),
            model_name: None,
            max_tokens: None,
            max_window: None,
            supports_images: Some(true),
            reasoning: vec!["low".into(), "high".into(), "extra_high".into()],
            ide_client: false,
        };
        assert_eq!(resolve_v5_model(&alias_route), "Doubao-Seed-Code");
        assert_eq!(v5_reasoning_level(Some("max"), &alias_route), "extra_high");
        assert_eq!(v5_reasoning_level(Some("low"), &alias_route), "light");
        assert_eq!(v5_reasoning_level(None, &alias_route), "high");
    }

    #[test]
    fn v5_available_tool_list_meets_gateway_minimum_with_and_without_tools() {
        let plain = v5_available_tool_list(false);
        let plain_arr = plain.as_array().unwrap();
        assert_eq!(plain_arr.len(), V5_MIN_AVAILABLE_TOOL_SLOTS);
        assert!(!plain_arr.iter().any(|v| v == "ToolSearch" || v == "DeferExecuteTool"));
        let plain_unique: HashSet<&str> = plain_arr.iter().filter_map(Value::as_str).collect();
        assert_eq!(plain_unique.len(), V5_MIN_AVAILABLE_TOOL_SLOTS);

        let with_tools = v5_available_tool_list(true);
        let tools_arr = with_tools.as_array().unwrap();
        assert_eq!(tools_arr.len(), V5_MIN_AVAILABLE_TOOL_SLOTS);
        assert_eq!(tools_arr[0], json!("ToolSearch"));
        assert_eq!(tools_arr[1], json!("DeferExecuteTool"));
        let tools_unique: HashSet<&str> = tools_arr.iter().filter_map(Value::as_str).collect();
        assert_eq!(tools_unique.len(), V5_MIN_AVAILABLE_TOOL_SLOTS);
    }

    #[test]
    fn read_v5_carries_history_reasoning_content_into_prompt() {
        let messages = vec![
            json!({"role":"user","content":"first"}),
            json!({"role":"assistant","content":"answer","reasoning_content":"V5-HISTORY-THINK-MARKER"}),
            json!({"role":"user","content":"next"}),
        ];
        let fitted = read_v5(&messages, true, &HashMap::new(), Some(1_000_000));
        assert!(fitted.whole().contains("V5-HISTORY-THINK-MARKER"));
        let no_window = read_v5(&messages, true, &HashMap::new(), None);
        assert!(no_window.whole().contains("V5-HISTORY-THINK-MARKER"));
    }

}
