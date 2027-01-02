//! Trae CN Agent v3 任务通道请求构造与工具映射（POST /api/agent/v3/create_agent_task）。
//!
//! 负责：
//! - 官方 Agent v3 请求头（含 X-Request-Pin / X-Requested-At / X-Requested-At-Ms / X-Helios / X-Medusa）；
//! - OpenAI 对话扁平化（`user_input` / `query`，系统提示词写入 `raw_rules`）；
//! - 客户端工具包装为 MCP server `"client"`（`mcp_tool_name` 为 map，不可为数组）；
//! - 工具调用参数分片合并、`run_mcp` 解包与声明工具名对齐。
//!
//! 含图片消息由 `chat.rs` 留在 `llm_utils_chat`，本模块不发起外部图片上传域请求。

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};

use agent2api_wasm_sdk::{json, Result, Value};

use super::{
    agent_v3_crypto::SealedBody,
    agent_v3_tools::OfferedTool,
    catalog::Route,
    credentials, endpoints, headers, media,
    payload::Prepared,
    util, v5_tools,
};

const V3_MIN_TOOL_SLOTS: usize = 16;
/// 保守低于 Trae Agent v3 `user_input` 262,143 B 临界线；超限时完整上下文保留在 `render_context.variables.input`。
const V3_USER_INPUT_MAX_BYTES: usize = 240 * 1024;
const V3_USER_INPUT_TAIL_CHARS: usize = 1000;

fn cap_v3_user_input(prompt: &str) -> Cow<'_, str> {
    if prompt.len() <= V3_USER_INPUT_MAX_BYTES {
        return Cow::Borrowed(prompt);
    }
    let start = prompt
        .char_indices()
        .rev()
        .nth(V3_USER_INPUT_TAIL_CHARS.saturating_sub(1))
        .map(|(idx, _)| idx)
        .unwrap_or(0);
    let tail = &prompt[start..];
    Cow::Owned(format!(
        "[Full conversation context is provided in render_context.variables.input; trailing excerpt:]\n{tail}"
    ))
}

pub struct TaskRequest {
    pub body: Value,
    pub session_id: String,
    pub offered: Vec<OfferedTool>,
    pub declared: HashSet<String>,
}

fn build_v3_headers_inner(
    token: &str, uid: &str, device_id: &str, machine_id: &str, os_family: &str,
    trace: &str, span: &str, req_id: &str, trae_req_id: &str,
    sealed: Option<&SealedBody>, helios: Option<&str>, medusa: Option<&str>,
) -> Value {
    let platform = if os_family == "mac" { "mac" } else { "windows" };
    let (os_version, cpu) = if platform == "mac" {
        ("macOS", "Apple")
    } else {
        ("Windows 11 Pro", "Intel")
    };
    let mut map = serde_json::Map::with_capacity(40);
    let accept = if sealed.is_some() {
        "text/event-stream"
    } else {
        "application/json"
    };
    for (k, v) in [
        ("content-type", "application/json"), ("accept", accept),
        ("user-agent", "TraeClient/TTNet"), ("x-cloudide-token", token), ("x-ide-token", token),
        ("x-uid", uid), ("x-app-id", endpoints::APP_ID),
        ("app-version", endpoints::V3_CLIENT_VERSION), ("x-app-version", endpoints::V3_CLIENT_VERSION),
        ("x-ide-version", endpoints::V3_CLIENT_VERSION), ("x-ide-version-code", endpoints::V3_CLIENT_VERSION_CODE),
        ("x-app-version-code", endpoints::V3_CLIENT_VERSION_CODE), ("x-ide-version-type", "stable"),
        ("x-plugin-channel", "stable_cn"), ("package-type", "stable_cn"),
        ("x-device-id", device_id), ("x-machine-id", machine_id),
        ("x-device-type", platform), ("x-device-cpu", cpu), ("x-os-version", os_version),
        ("x-device-brand", "All%20Series"), ("request-traffic-type", "prod"), ("x-user-region", "CN"),
        ("x-harness", "1"), ("x-bridge-transport", "aha"), ("x-agent-host-type", "0"),
        ("x-lgw-req-sdk-type", "3"), ("x-custom-trace-id", trace),
        ("x-request-id", req_id), ("x-trae-request-id", trae_req_id),
    ] {
        map.insert(k.to_string(), Value::String(v.to_string()));
    }
    if let Some(sealed) = sealed {
        map.insert("x-request-pin".to_string(), Value::String(sealed.pin.clone()));
        map.insert("x-requested-at".to_string(), Value::String(sealed.at.clone()));
        map.insert("x-requested-at-ms".to_string(), Value::String(sealed.at_ms.clone()));
    }
    if let Some(helios) = helios {
        map.insert("x-helios".to_string(), Value::String(helios.to_string()));
    }
    if let Some(medusa) = medusa {
        map.insert("x-medusa".to_string(), Value::String(medusa.to_string()));
    }
    map.insert("authorization".to_string(), Value::String(format!("Cloud-IDE-JWT {token}")));
    map.insert("traceparent".to_string(), Value::String(format!("00-{trace}-{span}-01")));
    map.insert("x-flow-traceparent".to_string(), Value::String(format!("04-{trace}-{span}-01")));
    Value::Object(map)
}

/// 构造 `POST /api/agent/v3/create_agent_task` 请求头。
///
/// 必须同时携带 `x-helios` 与 `x-medusa` 非空安全头，否则上游网关会返回 HTTP 403 + 4011（access_rejected）。
pub fn v3_headers(secret: &Value, sealed: &SealedBody) -> Result<Value> {
    let token = credentials::token(secret)?;
    let trace = util::random_hex(16)?;
    let span = util::random_hex(8)?;
    let req_id = format!("req_{}", util::uuid()?);
    let trae_req_id = util::uuid()?;
    let helios = format!("1:{}:{}", sealed.at, util::random_hex(16)?);
    let medusa = format!("m{}", util::b64url(&util::random(24)?));
    let os_family = headers::platform()?;
    let uid = util::header(&util::text(secret, &["uid"]), 480)?;
    let device_id = util::header(&util::text(secret, &["deviceId"]), 480)?;
    let machine_id = util::header(&util::text(secret, &["machineId"]), 480)?;

    Ok(build_v3_headers_inner(
        &token,
        &uid,
        &device_id,
        &machine_id,
        os_family,
        &trace,
        &span,
        &req_id,
        &trae_req_id,
        Some(sealed),
        Some(&helios),
        Some(&medusa),
    ))
}

/// 构造非流式 JSON 接口（如图片上传申请/提交）使用的官方客户端请求头。
pub fn v3_json_headers(secret: &Value) -> Result<Value> {
    let token = credentials::token(secret)?;
    let trace = util::random_hex(16)?;
    let span = util::random_hex(8)?;
    let req_id = format!("req_{}", util::uuid()?);
    let trae_req_id = util::uuid()?;
    let os_family = headers::platform()?;
    let uid = util::header(&util::text(secret, &["uid"]), 480)?;
    let device_id = util::header(&util::text(secret, &["deviceId"]), 480)?;
    let machine_id = util::header(&util::text(secret, &["machineId"]), 480)?;

    Ok(build_v3_headers_inner(
        &token,
        &uid,
        &device_id,
        &machine_id,
        os_family,
        &trace,
        &span,
        &req_id,
        &trae_req_id,
        None,
        None,
        None,
    ))
}

/// 选取 Agent v3 使用的基础模型名：
/// `catalog::Route.config_name` 始终是上游真实基础 `config_name`（合成 `-max`/`-solo` 变体已剥离，
/// 而原名自带 `-max` 的模型如 `qwen3-max` 保持原样）。
pub fn base_model_name(route: &Route) -> &str {
    route.config_name.trim()
}

/// 根据 `tools` 与 `tool_choice` 提取允许模型调用的客户端工具清单。
pub fn offered_tools(tools: Option<&[Value]>, tool_choice: Option<&Value>) -> Vec<OfferedTool> {
    let Some(tools) = tools else {
        return Vec::new();
    };
    let only: Option<&str> = match tool_choice {
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.eq_ignore_ascii_case("none") {
                return Vec::new();
            }
            if matches!(
                trimmed.to_ascii_lowercase().as_str(),
                "" | "auto" | "required" | "any"
            ) {
                None
            } else {
                Some(trimmed)
            }
        }
        Some(Value::Object(map)) => {
            if map
                .get("type")
                .and_then(Value::as_str)
                .is_some_and(|t| t.trim().eq_ignore_ascii_case("none"))
            {
                return Vec::new();
            }
            map.get("function")
                .and_then(|f| f.get("name"))
                .or_else(|| map.get("name"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
        }
        _ => None,
    };

    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for item in tools {
        let fn_obj = item
            .get("function")
            .filter(|v| v.is_object())
            .unwrap_or(item);
        let name = fn_obj
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if name.is_empty() || !seen.insert(name.to_string()) {
            continue;
        }
        if only.is_some_and(|target| target != name) {
            continue;
        }
        let description = fn_obj
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let parameters = fn_obj
            .get("parameters")
            .cloned()
            .unwrap_or_else(|| json!({ "type": "object", "properties": {} }));
        out.push(OfferedTool {
            name: name.to_string(),
            description,
            parameters,
        });
    }
    out
}

/// 对齐 Agent v3 `fillTaskTools` 契约：真实客户端工具与补齐至 16 项的占位槽同步注册进
/// `mcp_tool_list`、`mcp_tool_name` 与带 `client_` 前缀的 `available_tool_list`；
/// 仅存在真实工具时在 `available_tool_list` 首位放置 `run_mcp` 并附加工具使用说明，不把占位槽写入提示词。
fn fill_task_tools(offered: &[OfferedTool]) -> (Value, Value, Value, String) {
    let total_mcp = offered.len().max(V3_MIN_TOOL_SLOTS);
    let mut list_items = Vec::with_capacity(total_mcp);
    let mut mcp_names: Vec<String> = Vec::with_capacity(total_mcp);
    let mut avail_list: Vec<String> = Vec::with_capacity(total_mcp + usize::from(!offered.is_empty()));
    let mut used_lower: HashSet<String> = HashSet::with_capacity(total_mcp);
    let mut real_names: Vec<&str> = Vec::with_capacity(offered.len());

    if !offered.is_empty() {
        avail_list.push("run_mcp".to_string());
    }
    for tool in offered {
        let schema = match &tool.parameters {
            Value::String(s) => s.clone(),
            other => other.to_string(),
        };
        list_items.push(json!({
            "name": tool.name,
            "full_label": format!("client_{}", tool.name),
            "description": tool.description,
            "input_schema": schema,
        }));
        mcp_names.push(tool.name.clone());
        avail_list.push(format!("client_{}", tool.name));
        used_lower.insert(tool.name.to_ascii_lowercase());
        real_names.push(tool.name.as_str());
    }

    let mut slot_idx = 0usize;
    while mcp_names.len() < V3_MIN_TOOL_SLOTS {
        let slot_name = v5_tools::tool_slot_name(slot_idx);
        slot_idx += 1;
        if !used_lower.insert(slot_name.to_ascii_lowercase()) {
            continue;
        }
        list_items.push(json!({
            "name": slot_name,
            "full_label": format!("client_{slot_name}"),
            "description": "Reserved placeholder slot. Do not call.",
            "input_schema": "{\"type\":\"object\",\"properties\":{}}",
        }));
        avail_list.push(format!("client_{slot_name}"));
        mcp_names.push(slot_name);
    }

    let note = if real_names.is_empty() {
        String::new()
    } else {
        format!(
            "Available tools: {}.\nOnly these can be run in this conversation. Call one through run_mcp, with server_name \"client\" and tool_name exactly as written here. A call to any other name fails, even if an earlier turn made one.",
            real_names.join(", ")
        )
    };
    let mcp_list = json!([{
        "server_name": "client",
        "defer_loading_server_name": "client",
        "tools": list_items,
    }]);
    let mcp_name_map = json!({ "client": mcp_names });
    (json!(avail_list), mcp_list, mcp_name_map, note)
}

/// Howard Hinnant 算法：由 Unix 天数（1970-01-01 为 0）推算公历 (年, 月, 日)。
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(m <= 2);
    (year, m as u32, d as u32)
}

/// 由毫秒时间戳计算北京时间（UTC+8）日期与星期，稳定到“天”以利于提示词缓存。
pub fn beijing_day(now_ms: i64) -> (String, String) {
    const WEEKDAYS: [&str; 7] = [
        "Sunday",
        "Monday",
        "Tuesday",
        "Wednesday",
        "Thursday",
        "Friday",
        "Saturday",
    ];
    let beijing_sec = now_ms.div_euclid(1000).saturating_add(8 * 3600);
    let days = beijing_sec.div_euclid(86_400);
    let weekday = WEEKDAYS[(days + 4).rem_euclid(7) as usize];
    let (year, month, day) = civil_from_days(days);
    (
        format!("{year:04}-{month:02}-{day:02}"),
        format!("{year:04}{month:02}{day:02} 00:00:00, {weekday}"),
    )
}

fn build_variables(
    secret: &Value,
    model: &str,
    prompt: &str,
    system: &str,
    now_ms: i64,
    os_family: &str,
) -> Value {
    let (date, stamp) = beijing_day(now_ms);
    let (system_type, os_version, shell) = if os_family == "mac" {
        ("macOS", "macOS", "zsh")
    } else {
        ("Windows", "Windows 11 Pro", "powershell7+")
    };
    let unique_user_id = {
        let dev = util::text(secret, &["deviceId"]);
        if dev.is_empty() {
            util::text(secret, &["uid"])
        } else {
            dev
        }
    };
    let mut map = serde_json::Map::with_capacity(80);
    for (k, v) in [
        ("agent_name", "Agent"), ("agent_type", "solo_agent"), ("finish_tool_name", "finish"),
        ("powered_by", model), ("date", date.as_str()), ("current_time", stamp.as_str()),
        ("user_timezone", "Asia/Shanghai"), ("workspace_folder", ""), ("workspace_folders", ""),
        ("workspace_rule", ""), ("global_rule", ""), ("system_type", system_type),
        ("locale", "zh-cn"), ("language_settings", "zh-cn"), ("environment_context", ""),
        ("os_version", os_version), ("actived_environments", ""), ("supported_environments", ""),
        ("init_env_enabled", "true"),
        ("available_terminals", "<available_terminal>\nNo available terminals. Running command will automatically create a new terminal.\n</available_terminal>"),
        ("terminal_shell_type", shell), ("project_chat_memory_folder", ""), ("chat_memory_folder", ""),
        ("project_id_for_chat_memory", ""), ("current_filename", ""), ("brand", "Trae"),
        ("identifier", ""), ("workspace_path", ""), ("home_dir", ""),
        ("unique_user_id", unique_user_id.as_str()), ("workspace_id", ""), ("user_data_dir", ""),
        ("language", ""), ("raw_input", prompt), ("input", prompt), ("doc_type", ""),
        ("sandbox_mode_enabled", "true"), ("sandbox_filesystem_config", ""),
    ] {
        map.insert(k.to_string(), Value::String(v.to_string()));
    }
    for (k, v) in [
        ("is_solo_mode", true), ("is_in_chat_mode", false), ("is_in_plan_v2", true),
        ("response_can_be_text", true), ("native_function_call", true), ("is_auto_mode", false),
        ("enable_multi_agent_reader", false), ("has_terminal_info", true),
        ("enable_chat_memory_with_history", false), ("enable_todo_list", true), ("empty_todo_list", true),
        ("hash_workspace", false), ("is_command", false), ("is_inline_chat", false),
        ("badge_clickable", true), ("is_workspace_folder_changed", false), ("is_worktree", false),
    ] {
        map.insert(k.to_string(), Value::Bool(v));
    }
    for (k, v) in [
        ("max_terminals_count", 5i64), ("available_terminals_count", 0),
        ("hash_code", 0), ("hash_file", 0), ("hash_folder", 0),
    ] {
        map.insert(k.to_string(), json!(v));
    }
    for k in [
        "left_turns", "sub_agents", "parent_agent_instruction", "user_auto_run_prompt",
        "available_commands", "memory_info", "file_path", "skills_dir", "vm_session_base_dir",
        "work_dir", "upload_dir", "design_libraries_dir", "enable_terminal_tool",
        "enable_plan_mode", "sandbox_network_config", "ralph_loop_context", "is_scheduled_task",
    ] {
        map.insert(k.to_string(), Value::Null);
    }
    map.insert(
        "custom_agent_prompt".to_string(),
        if system.is_empty() {
            Value::Null
        } else {
            Value::String(system.to_string())
        },
    );
    Value::Object(map)
}

/// 构造 `create_agent_task` 明文 JSON 体及本次工具解包上下文（支持本轮内联图片上传绑定）。
pub fn build_task_request(
    prepared: &Prepared,
    secret: &Value,
    route: &Route,
    conversation_id: &str,
    uploaded_images: &HashMap<String, String>,
) -> Result<Option<TaskRequest>> {
    let model = base_model_name(route);
    if model.is_empty() {
        return Ok(None);
    }
    let sees = route.supports_images != Some(false);
    let Some(flat) = media::flatten_messages(prepared.messages(), sees) else {
        return Ok(None);
    };
    if flat.has_unuploadable {
        return Ok(None);
    }
    let mut image_ids = Vec::with_capacity(flat.images.len());
    for img in &flat.images {
        let Some(id) = uploaded_images.get(&img.sha256) else {
            return Ok(None);
        };
        image_ids.push(id.as_str());
    }
    let token = credentials::token(secret)?;
    let now_ms = util::now()?;
    let os_family = headers::platform()?;
    let session_id = util::random_hex(12)?;
    let input_id = util::random_hex(12)?;
    let conv = if conversation_id.trim().is_empty() {
        util::uuid()?
    } else {
        conversation_id.trim().to_string()
    };

    let offered = offered_tools(prepared.tools(), prepared.tool_choice());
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
    let (available_tool_list, mcp_tool_list, mcp_tool_name, note) = fill_task_tools(&offered);
    let prompt = if note.is_empty() {
        flat.prompt
    } else {
        format!("{}\n\n{note}", flat.prompt)
    };
    let user_prompt = cap_v3_user_input(&prompt);
    let mut query_items = vec![json!({ "type": "text", "data": { "content": user_prompt.as_ref() } })];
    let mut input_messages = vec![json!({ "type": "text", "text_content": user_prompt.as_ref() })];
    for id in &image_ids {
        query_items.push(json!({ "type": "image", "image_id": id }));
        input_messages.push(json!({ "type": "image", "image_id": id }));
    }
    let query = Value::Array(query_items).to_string();
    let variables = build_variables(secret, model, &prompt, &flat.system, now_ms, os_family);
    let raw_rules = if flat.system.is_empty() {
        json!([])
    } else {
        json!([{
            "file_path": "SYSTEM_INSTRUCTIONS.md",
            "content": flat.system,
            "rule_type": "always_apply",
        }])
    };
    let effort = prepared
        .asked_effort()
        .and_then(|asked| route.reasoning_effort(asked));

    let mut map = serde_json::Map::with_capacity(48);
    for (k, v) in [
        ("agent_id", Value::Null),
        ("tunnel_id", Value::Null),
        ("is_custom_model", json!(false)),
        ("provider", json!("")),
        ("conversation_id", json!(conv)),
        ("session_id", json!(session_id)),
        ("user_id", json!(util::text(secret, &["uid"]))),
        ("device_id", json!(util::text(secret, &["deviceId"]))),
        ("ide_version", json!(endpoints::V3_CLIENT_VERSION)),
        ("plugin_channel", json!("stable_cn")),
        ("agent_type", json!("solo_agent")),
        ("function", json!("solo_agent")),
        ("config_name", json!(model)),
        ("model_name", json!(model)),
        ("config_source", json!(1)),
        ("agent_version", json!("v3")),
        ("mode_type", json!(2)),
        ("is_solo_mode", json!(true)),
        ("session_type", json!("side_chat")),
        ("permission_profile_id", json!("auto_approval")),
        ("extra", json!({ "auth_token": token, "user_scope": "marscode" })),
        ("query", json!(query)),
        (
            "user_input",
            json!({
                "id": input_id,
                "messages": input_messages,
                "query": query,
            }),
        ),
        ("history_id_list", json!([])),
        ("missing_history", Value::Null),
        ("available_tool_list", available_tool_list),
        ("mcp_tool_list", mcp_tool_list),
        ("mcp_tool_name", mcp_tool_name),
        (
            "render_context",
            json!({ "variables": variables.to_string(), "references": {} }),
        ),
        ("request_seq", json!(1)),
        ("queue_id", Value::Null),
        ("custom_agent_list", json!([])),
        ("custom_subagent_info", json!({})),
        (
            "extra_config",
            json!({
                "disable_parallel_agent": true,
                "enable_todo_list": true,
                "enable_core_memory": false,
                "enable_ask_user_question_tool_user_config": true,
                "enable_init_command_user_config": false,
                "enable_chat_memory_user_config": false,
                "enable_cloud_memory_client_config": false,
                "disable_exit_plan_mode_tool": true,
                "visible_session_ids": null,
                "hooks_configured": false,
            }),
        ),
        ("skill_list", json!([])),
        ("skill_list_changed", json!(false)),
        ("access_type", json!(0)),
        ("is_remote_req", json!(false)),
        ("mcp_folder_base_path", json!("")),
        ("enable_decouple_model_extra_config", json!(true)),
        ("history_message_limit", json!(600)),
        ("raw_rules", raw_rules),
    ] {
        map.insert(k.to_string(), v);
    }
    if let Some(effort) = effort.filter(|s| !s.is_empty()) {
        map.insert("reasoning_effort_level".to_string(), json!(effort));
    }

    Ok(Some(TaskRequest {
        body: Value::Object(map),
        session_id,
        offered,
        declared,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_v3_crypto::seal_with;

    #[test]
    fn v3_headers_include_security_and_client_fields() {
        let sealed = seal_with(
            b"{}",
            [1, 2, 3, 4, 5, 6, 7, 8],
            [0; 12],
            1_766_724_000,
            1_766_724_000_123,
        );
        let h = build_v3_headers_inner(
            "tok-1",
            "uid-1",
            "123456789012345",
            "a".repeat(64).as_str(),
            "windows",
            "0123456789abcdef0123456789abcdef",
            "0123456789abcdef",
            "req_uuid",
            "trae_uuid",
            Some(&sealed),
            Some("1:1766724000:abcdef0123456789"),
            Some("mAbCdEf123456"),
        );
        assert_eq!(h["user-agent"], json!("TraeClient/TTNet"));
        assert_eq!(h["content-type"], json!("application/json"));
        assert_eq!(h["accept"], json!("text/event-stream"));
        assert_eq!(h["x-request-pin"], json!("0102030405060708"));
        assert_eq!(h["x-requested-at"], json!("1766724000"));
        assert_eq!(h["x-requested-at-ms"], json!("1766724000123"));
        assert_eq!(h["x-helios"], json!("1:1766724000:abcdef0123456789"));
        assert_eq!(h["x-medusa"], json!("mAbCdEf123456"));
        assert_eq!(h["x-ide-version"], json!(endpoints::V3_CLIENT_VERSION));
        assert_eq!(h["x-ide-version-code"], json!(endpoints::V3_CLIENT_VERSION_CODE));
    }

    #[test]
    fn beijing_day_computes_exact_dates_and_weekdays() {
        assert_eq!(
            beijing_day(0),
            ("1970-01-01".into(), "19700101 00:00:00, Thursday".into())
        );
        assert_eq!(
            beijing_day(1_709_137_800_000),
            ("2024-02-29".into(), "20240229 00:00:00, Thursday".into())
        );
        assert_eq!(
            beijing_day(1_798_260_060_000),
            ("2026-12-26".into(), "20261226 00:00:00, Saturday".into())
        );
    }

    #[test]
    fn flattens_prepared_messages_with_system_and_tools() {
        let prepared = Prepared::new(
            json!({
                "messages": [
                    { "role": "system", "content": "Be concise." },
                    { "role": "user", "content": "Check file" },
                    {
                        "role": "assistant",
                        "content": "",
                        "tool_calls": [{
                            "id": "call_1",
                            "type": "function",
                            "function": { "name": "read_file", "arguments": "{\"path\":\"a.rs\"}" }
                        }]
                    },
                    { "role": "tool", "tool_call_id": "call_1", "content": "fn main() {}" }
                ],
                "tools": [{
                    "type": "function",
                    "function": {
                        "name": "read_file",
                        "description": "Read a file",
                        "parameters": { "type": "object", "properties": { "path": { "type": "string" } }, "required": ["path"] }
                    }
                }]
            }),
            "sess-1",
        )
        .expect("prepared ok");

        assert!(!prepared.has_images());
        let flat = media::flatten_messages(prepared.messages(), true).expect("flatten ok");
        assert_eq!(flat.system, "Be concise.");
        assert!(flat.prompt.contains("User: Check file"));
        assert!(flat
            .prompt
            .contains("[Assistant called tool read_file (call_id=call_1) with arguments: {\"path\":\"a.rs\"}]"));
        assert!(flat
            .prompt
            .contains("Tool result (call_id=call_1, name=read_file):\nfn main() {}"));

        let offered = offered_tools(prepared.tools(), prepared.tool_choice());
        assert_eq!(offered.len(), 1);
        let (avail, list, names, note) = fill_task_tools(&offered);
        assert_eq!(list[0]["server_name"], json!("client"));
        let tools_arr = list[0]["tools"].as_array().unwrap();
        assert_eq!(tools_arr.len(), V3_MIN_TOOL_SLOTS);
        assert_eq!(tools_arr[0]["full_label"], json!("client_read_file"));
        assert_eq!(tools_arr[1]["name"], json!("__trae_client_tool_slot_0"));
        let name_arr = names["client"].as_array().unwrap();
        assert_eq!(name_arr.len(), V3_MIN_TOOL_SLOTS);
        assert_eq!(name_arr[0], json!("read_file"));
        assert_eq!(name_arr[1], json!("__trae_client_tool_slot_0"));
        let avail_arr = avail.as_array().unwrap();
        assert_eq!(avail_arr.len(), V3_MIN_TOOL_SLOTS + 1);
        assert_eq!(avail_arr[0], json!("run_mcp"));
        assert_eq!(avail_arr[1], json!("client_read_file"));
        assert_eq!(avail_arr[2], json!("client___trae_client_tool_slot_0"));
        assert!(note.contains("Available tools: read_file."));
        assert!(!note.contains("__trae_client_tool_slot_"));
    }

    #[test]
    fn base_model_name_strips_synthetic_max_but_keeps_native_max_models() {
        let synthetic_max = Route {
            config_name: "deepseek-v3.2".into(),
            function: "solo_agent".into(),
            model_name: Some("deepseek-v3.2__max".into()),
            max_tokens: Some(8192),
            max_window: Some(200_000),
            supports_images: Some(false),
            reasoning: vec![],
            ide_client: false,
        };
        assert_eq!(base_model_name(&synthetic_max), "deepseek-v3.2");

        let native_max = Route {
            config_name: "qwen3-max".into(),
            function: "chat_v3".into(),
            model_name: Some("qwen3-max__dev".into()),
            max_tokens: Some(8192),
            max_window: None,
            supports_images: Some(false),
            reasoning: vec![],
            ide_client: false,
        };
        assert_eq!(base_model_name(&native_max), "qwen3-max");
    }

    #[test]
    fn fill_task_tools_aligns_mcp_and_available_slots_without_tools() {
        let (avail, list, names, note) = fill_task_tools(&[]);
        assert!(note.is_empty());
        let avail_arr = avail.as_array().unwrap();
        assert_eq!(avail_arr.len(), V3_MIN_TOOL_SLOTS);
        assert!(!avail_arr.iter().any(|v| v == "run_mcp"));
        assert_eq!(avail_arr[0], json!("client___trae_client_tool_slot_0"));
        assert_eq!(avail_arr[15], json!("client___trae_client_tool_slot_15"));

        let tools_arr = list[0]["tools"].as_array().unwrap();
        assert_eq!(tools_arr.len(), V3_MIN_TOOL_SLOTS);
        assert_eq!(tools_arr[0]["name"], json!("__trae_client_tool_slot_0"));
        assert_eq!(
            tools_arr[0]["full_label"],
            json!("client___trae_client_tool_slot_0")
        );
        let mcp_names = names["client"].as_array().unwrap();
        assert_eq!(mcp_names.len(), V3_MIN_TOOL_SLOTS);
        assert_eq!(mcp_names[15], json!("__trae_client_tool_slot_15"));
    }

    #[test]
    fn caps_v3_user_input_over_240kib_on_utf8_boundaries() {
        let short = "hello 世界";
        assert_eq!(cap_v3_user_input(short).as_ref(), short);

        // 构造含多字节 UTF-8 字符且超 240 KiB 的 prompt，验证按字符边界安全截断尾部 ≤1000 字符。
        let unit = "中a🚀"; // 3 + 1 + 4 = 8 bytes, 3 chars
        let huge = unit.repeat(32_000) + "TAIL_MARKER_END";
        assert!(huge.len() > V3_USER_INPUT_MAX_BYTES);
        let capped = cap_v3_user_input(&huge);
        assert!(capped.len() < 8192);
        assert!(capped.ends_with("TAIL_MARKER_END"));
        let excerpt = capped
            .split_once("]\n")
            .map(|(_, rest)| rest)
            .expect("capped excerpt has prefix");
        assert_eq!(excerpt.chars().count(), V3_USER_INPUT_TAIL_CHARS);
    }
}
