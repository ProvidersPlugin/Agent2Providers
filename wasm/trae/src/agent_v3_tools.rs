//! Trae CN Agent v3 工具调用参数分片合并、`run_mcp` 解包与声明工具名对齐。

use std::collections::{HashMap, HashSet};

use agent2api_wasm_sdk::{json, Value};

#[derive(Clone, Debug)]
pub struct OfferedTool {
    pub name: String,
    pub description: String,
    pub parameters: Value,
}

struct ArgSlot {
    text: String,
    raw: Option<Value>,
    is_str: bool,
}

/// 合并 `create_agent_task` `tool_call` 事件的多个参数分片：
/// 字符串键支持前缀累积快照或增量拼接，非字符串键取最新完整值。
pub fn merge_args(pieces: &[Value]) -> Value {
    let mut order: Vec<String> = Vec::new();
    let mut slots: HashMap<String, ArgSlot> = HashMap::new();
    for piece in pieces {
        let parsed: Value;
        let obj = match piece {
            Value::Object(map) => map,
            Value::String(s) => match serde_json::from_str::<Value>(s) {
                Ok(v) => {
                    parsed = v;
                    let Some(map) = parsed.as_object() else {
                        continue;
                    };
                    map
                }
                Err(_) => continue,
            },
            _ => continue,
        };
        for (k, v) in obj {
            if !slots.contains_key(k) {
                order.push(k.clone());
                slots.insert(
                    k.clone(),
                    ArgSlot {
                        text: String::new(),
                        raw: None,
                        is_str: false,
                    },
                );
            }
            let slot = slots.get_mut(k).unwrap();
            if let Some(s) = v.as_str() {
                if s.is_empty() {
                    continue;
                }
                slot.is_str = true;
                if !slot.text.is_empty() && s.starts_with(slot.text.as_str()) {
                    slot.text = s.to_string();
                } else {
                    slot.text.push_str(s);
                }
            } else {
                slot.raw = Some(v.clone());
            }
        }
    }
    let mut out = serde_json::Map::new();
    for key in order {
        if let Some(slot) = slots.remove(&key) {
            if slot.is_str {
                out.insert(key, Value::String(slot.text));
            } else if let Some(raw) = slot.raw {
                out.insert(key, raw);
            }
        }
    }
    Value::Object(out)
}

/// 解包 `run_mcp { server_name, tool_name, args }` 为客户端声明的真实工具名与参数对象。
pub fn unwrap_call(name: &str, args: Value, declared: &HashSet<String>) -> (String, Value) {
    let obj_args = match args {
        Value::Object(map) => map,
        _ => return (name.to_string(), json!({})),
    };
    if name != "run_mcp" {
        let resolved = if !declared.contains(name) {
            name.strip_prefix("client_")
                .filter(|stripped| declared.contains(*stripped))
                .map(str::to_string)
                .unwrap_or_else(|| name.to_string())
        } else {
            name.to_string()
        };
        return (resolved, Value::Object(obj_args));
    }
    let raw_inner = obj_args
        .get("tool_name")
        .or_else(|| obj_args.get("name"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    if raw_inner.is_empty() {
        return (name.to_string(), Value::Object(obj_args));
    }
    let inner = if !declared.contains(&raw_inner) {
        raw_inner
            .strip_prefix("client_")
            .filter(|stripped| declared.contains(*stripped))
            .map(str::to_string)
            .unwrap_or(raw_inner)
    } else {
        raw_inner
    };
    let inner_args = match obj_args
        .get("args")
        .or_else(|| obj_args.get("arguments"))
    {
        Some(Value::String(s)) => match serde_json::from_str::<Value>(s) {
            Ok(Value::Object(map)) => Value::Object(map),
            Ok(_) => json!({}),
            Err(_) => json!({ "arguments": s }),
        },
        Some(Value::Object(map)) => Value::Object(map.clone()),
        _ => json!({}),
    };
    (inner, inner_args)
}

fn plain_name(name: &str) -> String {
    name.chars()
        .filter(|ch| !ch.is_whitespace() && !matches!(*ch, '_' | '.' | '-'))
        .map(|ch| ch.to_ascii_lowercase())
        .collect()
}

struct ToolShape {
    props: serde_json::Map<String, Value>,
    required: Vec<String>,
}

fn shape_of(tool: &OfferedTool) -> ToolShape {
    let parsed: Option<Value> = match &tool.parameters {
        Value::String(s) => serde_json::from_str(s).ok(),
        Value::Object(_) => Some(tool.parameters.clone()),
        _ => None,
    };
    let props = parsed
        .as_ref()
        .and_then(|v| v.get("properties"))
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let required = parsed
        .as_ref()
        .and_then(|v| v.get("required"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_string)
        .collect();
    ToolShape { props, required }
}

fn schema_takes(prop: &Value, value: &Value) -> bool {
    let value_type = match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    };
    let types: Vec<&str> = match prop.get("type") {
        Some(Value::String(s)) => vec![s.as_str()],
        Some(Value::Array(arr)) => arr.iter().filter_map(Value::as_str).collect(),
        _ => Vec::new(),
    };
    if !types.is_empty() && !types.contains(&value_type) {
        let is_int = value.as_i64().is_some() || value.as_u64().is_some();
        if !(value_type == "number" && is_int && types.contains(&"integer")) {
            return false;
        }
    }
    if let Some(allowed) = prop.get("enum").and_then(Value::as_array) {
        return allowed.contains(value);
    }
    true
}

fn fits_shape(args: &Value, shape: &ToolShape) -> bool {
    let Some(map) = args.as_object() else {
        return false;
    };
    shape.required.iter().all(|k| map.contains_key(k))
        && map
            .iter()
            .all(|(k, v)| shape.props.get(k).is_some_and(|prop| schema_takes(prop, v)))
}

fn is_starts_agent_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    let tail = lower.rsplit_once("__").map(|(_, t)| t).unwrap_or(&lower);
    if tail == "task" {
        return true;
    }
    let rest = tail
        .strip_prefix("spawn")
        .or_else(|| tail.strip_prefix("run"))
        .or_else(|| tail.strip_prefix("start"))
        .or_else(|| tail.strip_prefix("launch"))
        .map(|s| s.strip_prefix('_').or_else(|| s.strip_prefix('-')).unwrap_or(s))
        .unwrap_or(tail);
    let rest = rest
        .strip_prefix("sub")
        .map(|s| s.strip_prefix('_').or_else(|| s.strip_prefix('-')).unwrap_or(s))
        .unwrap_or(rest);
    rest == "agent"
}

fn words_carry_context(text: &str) -> bool {
    let tokens: Vec<String> = text
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '\''))
        .filter(|w| !w.is_empty())
        .map(|w| w.to_ascii_lowercase())
        .collect();
    for i in 0..tokens.len() {
        let prev_neg = i > 0
            && (matches!(tokens[i - 1].as_str(), "not" | "never" | "without")
                || tokens[i - 1].ends_with("n't"));
        if prev_neg {
            continue;
        }
        if matches!(tokens[i].as_str(), "fork" | "inherit") {
            return true;
        }
        if tokens[i] == "already" && tokens.get(i + 1).is_some_and(|next| next == "sees") {
            return true;
        }
    }
    false
}

fn mentions_omit_fork(text: &str) -> bool {
    for sentence in text.split(['.', '\n']) {
        let lower = sentence.to_ascii_lowercase();
        if let Some(pos) = lower.find("omit") {
            if lower[pos..].contains("fork") {
                return true;
            }
        }
    }
    false
}

fn starts_fresh(tool: &OfferedTool) -> bool {
    let shape = shape_of(tool);
    let Some(prompt_prop) = shape.props.get("prompt") else {
        return false;
    };
    if !is_starts_agent_name(&tool.name)
        || !schema_takes(prompt_prop, &Value::String(String::new()))
        || shape
            .props
            .keys()
            .any(|k| k.to_ascii_lowercase().contains("fork"))
    {
        return false;
    }
    let first_sentence = tool.description.split(['.', '\n']).next().unwrap_or("");
    let prompt_desc = prompt_prop
        .get("description")
        .and_then(Value::as_str)
        .unwrap_or("");
    !words_carry_context(first_sentence)
        && !words_carry_context(prompt_desc)
        && !mentions_omit_fork(&tool.description)
}

fn fresh_agent_call(args: &Value, offered: &[OfferedTool]) -> Option<(String, Value)> {
    const TRAE_AGENTS: [&str; 3] = ["search", "generalpurposetask", "linuxoperationexpert"];
    const AGENT_TYPE_KEYS: [&str; 4] = ["subagent_type", "agent_type", "agent_preset", "agent"];

    let candidates: Vec<&OfferedTool> = offered.iter().filter(|t| starts_fresh(t)).collect();
    if candidates.len() != 1 || candidates[0].name.contains("__") {
        return None;
    }
    let tool = candidates[0];
    let shape = shape_of(tool);
    let map = args.as_object()?;

    let mut work: Vec<&str> = Vec::new();
    for key in ["query", "prompt"] {
        if let Some(s) = map.get(key).and_then(Value::as_str).filter(|s| !s.is_empty()) {
            if !work.contains(&s) {
                work.push(s);
            }
        }
    }
    if work.len() != 1 || work[0].trim().is_empty() {
        return None;
    }

    let mut out = serde_json::Map::new();
    for (k, v) in map {
        if matches!(
            k.as_str(),
            "query" | "prompt" | "subagent_type" | "response_language"
        ) || v.is_null()
            || v.as_str() == Some("")
        {
            continue;
        }
        out.insert(k.clone(), v.clone());
    }
    out.insert("prompt".to_string(), Value::String(work[0].to_string()));
    if let Some(lang) = map
        .get("response_language")
        .filter(|v| !v.is_null() && v.as_str() != Some(""))
    {
        if shape.props.contains_key("response_language") {
            out.insert("response_language".to_string(), lang.clone());
        }
    }
    if let Some(kind) = map
        .get("subagent_type")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        if let Some(field) = AGENT_TYPE_KEYS
            .iter()
            .copied()
            .find(|k| shape.props.contains_key(*k))
        {
            if !out.contains_key(field) {
                let allowed = shape.props[field].get("enum").and_then(Value::as_array);
                let accept = match allowed {
                    Some(list) => list.iter().any(|v| v.as_str() == Some(kind)),
                    None => {
                        field == "subagent_type"
                            && !TRAE_AGENTS.contains(&plain_name(kind).as_str())
                    }
                };
                if accept {
                    out.insert(field.to_string(), Value::String(kind.to_string()));
                }
            }
        }
    }
    let out_val = Value::Object(out);
    fits_shape(&out_val, &shape).then(|| (tool.name.clone(), out_val))
}

/// 将模型误调的内置/大小写差异工具名对齐到客户端声明的工具；无法确定匹配时保持原样。
pub fn declared_call(
    name: String,
    args: Value,
    declared: &HashSet<String>,
    offered: &[OfferedTool],
) -> (String, Value) {
    if declared.contains(&name) {
        return (name, args);
    }
    let normalized = plain_name(&name);
    let matched: Vec<&OfferedTool> = offered
        .iter()
        .filter(|t| plain_name(&t.name) == normalized)
        .collect();
    if matched.len() == 1 && fits_shape(&args, &shape_of(matched[0])) {
        return (matched[0].name.clone(), args);
    }
    if normalized == "task" {
        if let Some(mapped) = fresh_agent_call(&args, offered) {
            return mapped;
        }
    }
    (name, args)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merges_tool_args_unwraps_run_mcp_and_aligns_declared_calls() {
        let merged = merge_args(&[
            json!({ "server_name": "client", "tool_name": "client_read_file", "args": "{\"pa" }),
            json!({ "args": "{\"path\":\"src/lib.rs\"}" }),
        ]);
        assert_eq!(merged["server_name"], json!("client"));
        assert_eq!(merged["tool_name"], json!("client_read_file"));
        assert_eq!(merged["args"], json!("{\"path\":\"src/lib.rs\"}"));

        let declared: HashSet<String> = ["read_file".to_string(), "sub_agent".to_string()]
            .into_iter()
            .collect();
        let (name, args) = unwrap_call("run_mcp", merged, &declared);
        assert_eq!(name, "read_file");
        assert_eq!(args, json!({ "path": "src/lib.rs" }));

        let offered = vec![
            OfferedTool {
                name: "read_file".into(),
                description: "Read".into(),
                parameters: json!({ "type": "object", "properties": { "path": { "type": "string" } }, "required": ["path"] }),
            },
            OfferedTool {
                name: "sub_agent".into(),
                description: "Launch a fresh subagent".into(),
                parameters: json!({ "type": "object", "properties": { "prompt": { "type": "string" } }, "required": ["prompt"] }),
            },
        ];

        let (aligned, _) = declared_call(
            "ReadFile".into(),
            json!({ "path": "a.rs" }),
            &declared,
            &offered,
        );
        assert_eq!(aligned, "read_file");

        let (task_name, task_args) = declared_call(
            "Task".into(),
            json!({ "query": "inspect logs", "subagent_type": "Search", "response_language": "zh" }),
            &declared,
            &offered,
        );
        assert_eq!(task_name, "sub_agent");
        assert_eq!(task_args, json!({ "prompt": "inspect logs" }));
    }
}
