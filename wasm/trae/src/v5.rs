//! Trae CN Agent v5 通道请求构造（POST https://api5-normal.mchost.guru/api/agent/v5/generate）。
//!
//! 负责：
//! - Trae CN 3.4.44（20261222）官方 v5 加密请求头（复用 `agent_v3_crypto::seal`）；
//! - 隐藏模型别名映射（`Doubao_1_6` / `doubao-for-auto` → `Doubao-Seed-Code`）；
//! - 长对话输入 token 预算裁剪（CJK 0.6 / 非 CJK 0.4，控制在 180k 以内避免触发 4026 压缩拒绝）；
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
const INPUT_TOKEN_BUDGET: usize = 180_000;
const OMITTED_NOTICE: &str = "[Earlier messages were omitted.]";
const CUT_START_NOTICE: &str = "[The start of this message was omitted.]\n";

pub struct V5ContinuationContext {
    pub turn: Value,
    pub turn_context: Value,
    pub options: Value,
    pub render_state: Value,
    pub biz_context: Value,
    pub compaction_capabilities: Value,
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
    let (os_version, cpu) = match os_family {
        "mac" => ("macOS", "Apple"),
        "linux" => ("Linux", "Intel"),
        _ => ("Windows 11 Pro", "Intel"),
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
        ("x-device-type", os_family),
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
        ("x-lscbd-platform", os_family),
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

fn char_token_tenths(ch: char) -> usize {
    let code = ch as u32;
    if (0x2E80..=0x9FFF).contains(&code)
        || (0xF900..=0xFAFF).contains(&code)
        || (0xFE30..=0xFE4F).contains(&code)
        || (0xFF00..=0xFFEF).contains(&code)
    {
        6 // 0.6 token/char
    } else {
        4 // 0.4 token/char（覆盖代码/JSON/工具输出密度，防止越过 ~190k compaction 阈值）
    }
}

pub fn estimate_tokens(text: &str) -> usize {
    let tenths: usize = text.chars().map(char_token_tenths).sum();
    tenths.div_ceil(10)
}

fn tail_within_budget(text: &str, token_budget: usize) -> &str {
    let mut tenths_left = token_budget.saturating_mul(10);
    let mut start = text.len();
    for (idx, ch) in text.char_indices().rev() {
        let cost = char_token_tenths(ch);
        if cost > tenths_left {
            break;
        }
        tenths_left -= cost;
        start = idx;
    }
    &text[start..]
}

fn plain_prompt(messages: &[Value]) -> String {
    let mut blocks = Vec::new();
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
        if trimmed.is_empty() {
            continue;
        }
        if matches!(role.as_str(), "system" | "developer") {
            blocks.push(trimmed.to_string());
        } else if role == "assistant" {
            blocks.push(format!("Assistant: {trimmed}"));
        } else {
            blocks.push(format!("User: {trimmed}"));
        }
    }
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
) -> ReadV5 {
    if let Some(flat) = media::flatten_messages(messages, sees) {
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
        prompt: plain_prompt(messages),
        image_ids: Vec::new(),
        has_unuploadable: false,
    }
}

fn fit_v5(
    messages: &[Value],
    sees: bool,
    uploaded_images: &HashMap<String, String>,
    offered: &[OfferedTool],
) -> ReadV5 {
    let all = read_v5(messages, sees, uploaded_images);
    if all.has_unuploadable {
        return all;
    }
    let tool_bytes: usize = offered
        .iter()
        .map(|t| t.name.len() + t.description.len() + t.parameters.to_string().len() + 64)
        .sum();
    let tool_overhead = (tool_bytes.saturating_mul(35)).div_ceil(100).saturating_add(200);
    let budget = INPUT_TOKEN_BUDGET
        .saturating_sub(tool_overhead)
        .max(INPUT_TOKEN_BUDGET / 4);
    if estimate_tokens(&all.whole()) <= budget {
        return all;
    }

    let is_sys = |m: &Value| {
        matches!(
            m.get("role")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_ascii_lowercase()
                .as_str(),
            "system" | "developer"
        )
    };
    let sys: Vec<&Value> = messages.iter().filter(|m| m.is_object() && is_sys(m)).collect();
    let rest: Vec<&Value> = messages
        .iter()
        .filter(|m| m.is_object() && !is_sys(m))
        .collect();
    let empty_imgs = HashMap::new();
    let msg_cost = |m: &Value| -> usize {
        let single = read_v5(std::slice::from_ref(m), false, &empty_imgs);
        estimate_tokens(&single.whole()).saturating_add(10)
    };
    let sys_cost: usize = sys.iter().map(|m| msg_cost(m)).sum();
    let costs: Vec<usize> = rest.iter().map(|m| msg_cost(m)).collect();
    let mut left = budget.saturating_sub(sys_cost).saturating_sub(10);

    let mut keep_first = rest.len() > 1 && costs[0] <= left / 4;
    if keep_first {
        left = left.saturating_sub(costs[0]);
    }
    let mut from = rest.len();
    while from > usize::from(keep_first) && costs[from - 1] <= left {
        from -= 1;
        left = left.saturating_sub(costs[from]);
    }
    if !rest.is_empty() && from == rest.len() {
        from -= 1;
    }

    let build_slice = |keep_first: bool, from: usize| -> ReadV5 {
        let mut combined = Vec::with_capacity(sys.len() + rest.len() + 1);
        for m in &sys {
            combined.push((*m).clone());
        }
        if from > usize::from(keep_first) {
            combined.push(json!({ "role": "system", "content": OMITTED_NOTICE }));
        }
        if keep_first && !rest.is_empty() {
            combined.push(rest[0].clone());
        }
        for m in &rest[from..] {
            combined.push((*m).clone());
        }
        read_v5(&combined, sees, uploaded_images)
    };

    let mut out = build_slice(keep_first, from);
    while estimate_tokens(&out.whole()) > budget && (keep_first || from + 1 < rest.len()) {
        let mut over = estimate_tokens(&out.whole()).saturating_sub(budget);
        if from + 1 >= rest.len() {
            keep_first = false;
        } else {
            while over > 0 && from + 1 < rest.len() {
                over = over.saturating_sub(costs[from]);
                from += 1;
            }
        }
        out = build_slice(keep_first, from);
    }

    if estimate_tokens(&out.whole()) <= budget {
        return out;
    }
    let sys_tokens = estimate_tokens(&out.system);
    if !out.system.is_empty() && sys_tokens <= budget / 2 {
        let tail = tail_within_budget(&out.prompt, budget.saturating_sub(sys_tokens).saturating_sub(20));
        out.prompt = format!("{CUT_START_NOTICE}{tail}");
        out
    } else {
        let whole = out.whole();
        let tail = tail_within_budget(&whole, budget.saturating_sub(20));
        out.system.clear();
        out.prompt = format!("{CUT_START_NOTICE}{tail}");
        out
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
    let fitted = fit_v5(prepared.messages(), sees, uploaded_images, &offered);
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

    let fn_name = route.function.trim();
    if let Some(agent) = body.pointer_mut("/run_context/agent").and_then(Value::as_object_mut) {
        agent.insert("model_name".to_string(), json!(cfg));
        agent.insert("config_name".to_string(), json!(cfg));
        if !fn_name.is_empty() {
            agent.insert("agent_type".to_string(), json!(fn_name));
            agent.insert("agent_id".to_string(), json!(fn_name));
            agent.insert("function".to_string(), json!(fn_name));
            agent.insert(
                "agent_name".to_string(),
                json!(if fn_name == "solo_agent" { "Agent" } else { fn_name }),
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
    let (system_type, os_version, shell) = match os_family {
        "mac" => ("macOS", "macOS", "zsh"),
        "linux" => ("Linux", "Linux", "bash"),
        _ => ("Windows", "Windows 11 Pro", "powershell5"),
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
                json!(["ToolSearch", "DeferExecuteTool"]),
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
            cap.insert("available_tool_list".into(), json!([]));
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
        assert!(h.get("x-helios").is_none());
        assert!(h.get("x-medusa").is_none());
    }

    #[test]
    fn fits_dense_long_conversation_within_180k_budget() {
        let dense = r#"{"k":1234567890,"v":"abcdefghij"},"#.repeat(8_000);
        let mut messages = vec![json!({ "role": "user", "content": "the main task" })];
        for i in 0..6 {
            messages.push(json!({
                "role": if i % 2 == 1 { "assistant" } else { "user" },
                "content": format!("turn {i} {dense}")
            }));
        }
        messages.push(json!({ "role": "user", "content": "final question" }));

        let fitted = fit_v5(&messages, true, &HashMap::new(), &[]);
        let whole = fitted.whole();
        assert!(whole.contains("final question"));
        assert!(whole.contains(OMITTED_NOTICE));
        assert!(estimate_tokens(&whole) <= INPUT_TOKEN_BUDGET);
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
}
