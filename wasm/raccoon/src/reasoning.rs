//! 1.1.5 Box-Agent 思考字段规则，显式设置优先；仅已证实的模型家族作转换。

use agent2api_wasm_sdk::{json, Error, Result, Value};
use serde_json::Map;

const RANKED_EFFORTS: &[&str] = &["minimal", "low", "medium", "high", "xhigh", "max"];

fn family(model: &str) -> &'static str {
    let model = model
        .rsplit('/')
        .next()
        .unwrap_or(model)
        .trim()
        .to_ascii_lowercase();
    // 只有这个上游型号有命名档位的实测记录，其他 DeepSeek 和豆包仍按开关处理。
    if model == "sn-deepseek-v4-1-flash-1017" {
        "named_effort"
    } else if ["sn-deepseek-", "deepseek-", "sn-doubao-", "doubao-"]
        .iter()
        .any(|prefix| model.starts_with(prefix))
    {
        "thinking"
    } else if model.starts_with("sn-glm-5-3") || model.starts_with("sn-kimi-k3") {
        "low_high"
    } else if model.starts_with("sn-sensenova-") || model.starts_with("raccoon-") {
        "effort"
    } else {
        ""
    }
}
pub fn supported(model: &str) -> bool {
    !family(model).is_empty()
}
fn rank(level: &str) -> Option<usize> {
    RANKED_EFFORTS
        .iter()
        .position(|effort| effort.eq_ignore_ascii_case(level.trim()))
}
fn named_effort(level: &str) -> Option<&'static str> {
    RANKED_EFFORTS
        .iter()
        .copied()
        .chain(["ultra"])
        .find(|effort| effort.eq_ignore_ascii_case(level.trim()))
}
fn off(level: &str) -> bool {
    let level = level.trim();
    level.eq_ignore_ascii_case("off") || level.eq_ignore_ascii_case("none")
}
fn explicit(body: &Value) -> bool {
    [
        "reasoning_effort",
        "reasoningEffort",
        "reasoning",
        "thinking",
        "enable_thinking",
    ]
    .iter()
    .any(|key| body.get(*key).is_some_and(|value| !value.is_null()))
        || ["thinking", "reasoning_effort", "enable_thinking"]
            .iter()
            .any(|key| {
                body["extra_body"]
                    .get(*key)
                    .is_some_and(|value| !value.is_null())
            })
}
pub fn patch(level: &str, model: &str, body: &Value) -> Value {
    let skip = |reason: &str| json!({ "action": "skip", "reason": reason });
    let kind = family(model);
    if explicit(body)
        || (kind == "named_effort"
            && body
                .pointer("/extra_body/reasoningEffort")
                .is_some_and(|value| !value.is_null()))
    {
        return skip("客户端已指定思考参数，保留原值");
    }
    if kind == "named_effort" {
        return match named_effort(level) {
            Some(effort) => {
                json!({ "action": "set", "field": "reasoning_effort", "value": effort })
            }
            None => skip("该模型不注入关闭思考或未确认的档位"),
        };
    }
    let Some(rank) = rank(level) else {
        return skip("关闭思考或未知档位不注入绑定");
    };
    let (field, value) = match kind {
        "thinking" => {
            let mut extra = body["extra_body"].as_object().cloned().unwrap_or_default();
            extra.insert("thinking".into(), json!({ "type": "enabled" }));
            ("extra_body", Value::Object(extra))
        }
        "low_high" => (
            "reasoning_effort",
            json!(if rank <= 1 { "low" } else { "high" }),
        ),
        "effort" => (
            "reasoning_effort",
            json!(match rank {
                0 | 1 => "low",
                2 => "medium",
                _ => "high",
            }),
        ),
        _ => return skip("该模型没有已确认的思考参数"),
    };
    json!({ "action": "set", "field": field, "value": value })
}
pub fn normalize(body: &Value, model: &str) -> Result<Value> {
    let mut body = body.clone();
    let fields = body
        .as_object_mut()
        .ok_or_else(|| Error::http(400, "小浣熊请求体必须是JSON对象"))?;
    let kind = family(model);
    if kind == "named_effort" {
        normalize_named_effort(fields)?;
    } else if !fields.contains_key("reasoning_effort") {
        if let Some(effort) = fields.remove("reasoningEffort") {
            fields.insert("reasoning_effort".into(), effort);
        }
    }
    match kind {
        "named_effort" | "thinking" => thinking(fields)?,
        "low_high" => {
            if fields
                .get("thinking")
                .is_some_and(|value| value["type"] == "disabled")
            {
                fields.remove("thinking");
                fields.insert("reasoning_effort".into(), json!("low"));
            } else if let Some(effort) = fields.get("reasoning_effort").and_then(Value::as_str) {
                let mapped = if off(effort) || rank(effort).is_some_and(|rank| rank <= 1) {
                    Some("low")
                } else if rank(effort).is_some() {
                    Some("high")
                } else {
                    None
                };
                if let Some(mapped) = mapped {
                    fields.insert("reasoning_effort".into(), json!(mapped));
                }
            }
        }
        _ => {}
    }
    Ok(body)
}
fn normalize_named_effort(fields: &mut Map<String, Value>) -> Result<()> {
    let mut selected = None;
    for key in ["reasoning_effort", "reasoningEffort"] {
        let direct = fields.remove(key);
        let nested = fields
            .get_mut("extra_body")
            .and_then(Value::as_object_mut)
            .and_then(|extra| extra.remove(key));
        for raw in [direct, nested]
            .into_iter()
            .flatten()
            .filter(|value| !value.is_null())
        {
            let level = raw.as_str().and_then(|value| {
                if off(value) { Some("off") } else { named_effort(value) }
            }).ok_or_else(|| Error::http(400, "小浣熊此模型不支持该思考档位。可用档位：minimal、low、medium、high、xhigh、max、ultra；关闭请用 off 或 none。"))?;
            if selected
                .replace(level)
                .is_some_and(|previous| previous != level)
            {
                return Err(Error::http(
                    400,
                    "小浣熊请求指定了不同的思考档位，请只保留一个。",
                ));
            }
        }
    }
    if let Some(level) = selected {
        let mode = explicit_thinking(fields).and_then(|value| value["type"].as_str());
        if (mode == Some("disabled") && level != "off")
            || (mode == Some("enabled") && level == "off")
        {
            return Err(Error::http(400, "小浣熊请求中的思考开关与档位冲突。"));
        }
        fields.insert("reasoning_effort".into(), json!(level));
    }
    Ok(())
}
fn explicit_thinking(fields: &Map<String, Value>) -> Option<&Value> {
    fields
        .get("extra_body")
        .and_then(|extra| extra.get("thinking"))
        .filter(|value| !value.is_null())
        .or_else(|| fields.get("thinking").filter(|value| !value.is_null()))
}
fn thinking(fields: &mut Map<String, Value>) -> Result<()> {
    if fields
        .get("extra_body")
        .is_some_and(|value| !value.is_null() && !value.is_object())
    {
        return Err(Error::http(400, "小浣熊extra_body必须是JSON对象"));
    }
    let explicit = explicit_thinking(fields).cloned();
    let off = fields
        .get("reasoning_effort")
        .and_then(Value::as_str)
        .is_some_and(off);
    if let Some(thinking) = explicit.or_else(|| off.then(|| json!({ "type": "disabled" }))) {
        if !fields.get("extra_body").is_some_and(Value::is_object) {
            fields.insert("extra_body".into(), json!({}));
        }
        if let Some(extra) = fields.get_mut("extra_body").and_then(Value::as_object_mut) {
            extra.insert("thinking".into(), thinking);
        }
        fields.remove("thinking");
        if off {
            fields.remove("reasoning_effort");
        }
    }
    Ok(())
}
pub fn outbound(body: &Value) -> Value {
    body["reasoning_effort"]
        .as_str()
        .map(|value| json!(value))
        .unwrap_or_else(|| {
            match body
                .pointer("/extra_body/thinking/type")
                .or_else(|| body.pointer("/thinking/type"))
                .and_then(Value::as_str)
            {
                Some("disabled") => json!("off"),
                _ => Value::Null,
            }
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    const FLASH: &str = "sn-deepseek-v4-1-flash-1017";

    #[test]
    fn named_levels_survive_binding_and_normalization() {
        for level in ["minimal", "low", "medium", "high", "xhigh", "max", "ultra"] {
            let binding = patch(level, FLASH, &json!({}));
            assert_eq!(
                binding,
                json!({"action":"set", "field":"reasoning_effort", "value":level})
            );
            let wire = normalize(&json!({"reasoningEffort":level.to_uppercase()}), FLASH).unwrap();
            assert_eq!(wire, json!({"reasoning_effort":level}));
            assert_eq!(outbound(&wire), level);
        }
        for model in ["sn-doubao-test", "sn-deepseek-other"] {
            assert_eq!(patch("max", model, &json!({}))["field"], "extra_body");
            assert_eq!(patch("ultra", model, &json!({}))["action"], "skip");
        }
    }

    #[test]
    fn switches_and_invalid_efforts_are_not_levels() {
        let enabled = json!({"thinking":{"type":"enabled"}});
        assert_eq!(outbound(&normalize(&enabled, FLASH).unwrap()), Value::Null);
        assert_eq!(
            outbound(&normalize(&json!({"reasoning_effort":"none"}), FLASH).unwrap()),
            "off"
        );
        let wire = normalize(&json!({"extra_body":{"thinking":{"type":"enabled"}, "reasoningEffort":" Max ", "keep":1}}), FLASH).unwrap();
        assert_eq!(
            wire,
            json!({"reasoning_effort":"max", "extra_body":{"thinking":{"type":"enabled"}, "keep":1}})
        );
        for body in [
            json!({"reasoning_effort":"unknown", "thinking":{"type":"enabled"}}),
            json!({"extra_body":{"reasoning_effort":2}}),
            json!({"reasoning_effort":"max", "reasoningEffort":"low"}),
            json!({"reasoning_effort":"off", "thinking":{"type":"enabled"}}),
        ] {
            assert_eq!(normalize(&body, FLASH).unwrap_err().status, Some(400));
        }
    }
}
