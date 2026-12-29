//! 小浣熊统一思考档位规则（对齐 Box-Agent 1.2.9+ / model_catalog `params.raccoon_thinking`）。
//! 托管模型统一通过顶层 `raccoon_thinking_level`（`off` / `level_1`..`level_5`）控制，
//! 清理上游会过滤的原生思考字段；显式 `managed: false` 的特例模型保留旧原生字段路径。

use super::models;
use agent2api_wasm_sdk::{json, Error, Result, Value};
use serde_json::Map;

const RANKED_EFFORTS: &[&str] = &["minimal", "low", "medium", "high", "xhigh", "max"];
const LEVEL_NAMES: [&str; 5] = ["level_1", "level_2", "level_3", "level_4", "level_5"];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ThinkingLevel {
    pub value: &'static str,
    pub label: String,
    pub rank: u8,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ThinkingCapability {
    pub managed: bool,
    pub supported: bool,
    pub can_disable: bool,
    pub default_level: Option<String>,
    pub levels: Vec<ThinkingLevel>,
}

fn level_rank(raw: &str) -> Option<u8> {
    let trimmed = raw.trim().to_ascii_lowercase();
    let suffix = trimmed
        .strip_prefix("level_")
        .or_else(|| trimmed.strip_prefix("level-"))?;
    let rank: u8 = suffix.parse().ok()?;
    (1..=5).contains(&rank).then_some(rank)
}

fn level_name(rank: u8) -> &'static str {
    LEVEL_NAMES[rank.clamp(1, 5) as usize - 1]
}

fn effort_target_rank(raw: &str) -> Option<u8> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "fast" | "minimal" => Some(1),
        "low" => Some(2),
        "medium" => Some(3),
        "high" => Some(4),
        "xhigh" | "max" | "ultra" => Some(5),
        _ => None,
    }
}

fn off(level: &str) -> bool {
    let level = level.trim();
    level.eq_ignore_ascii_case("off") || level.eq_ignore_ascii_case("none")
}

/// 解析并校验上游 `params.raccoon_thinking` 或已归一化的 `raccoonThinking` 元数据。
pub fn parse_catalog_thinking(raw: &Value) -> Option<Value> {
    let cap = parse_capability(raw)?;
    let levels: Vec<Value> = cap
        .levels
        .iter()
        .map(|item| json!({ "value": item.value, "label": item.label }))
        .collect();
    let mut out = json!({
        "managed": cap.managed,
        "supported": cap.supported,
        "canDisable": cap.can_disable,
        "levels": levels,
    });
    if let Some(default_level) = cap.default_level {
        out["defaultLevel"] = json!(default_level);
    }
    Some(out)
}

pub fn parse_capability(raw: &Value) -> Option<ThinkingCapability> {
    let obj = raw.as_object()?;
    let managed = match obj.get("managed") {
        None => true,
        Some(value) => value.as_bool()?,
    };
    let supported = obj.get("supported")?.as_bool()?;
    let can_disable = obj
        .get("can_disable")
        .or_else(|| obj.get("canDisable"))?
        .as_bool()?;
    let raw_levels = obj
        .get("display_levels")
        .or_else(|| obj.get("levels"))?
        .as_array()?;
    let default_raw = obj.get("default_level").or_else(|| obj.get("defaultLevel"));
    let default_level = match default_raw {
        None | Some(Value::Null) => None,
        Some(value) => {
            let text = value.as_str()?.trim();
            if text.eq_ignore_ascii_case("off") {
                Some("off".to_string())
            } else if let Some(rank) = level_rank(text) {
                Some(level_name(rank).to_string())
            } else {
                return None;
            }
        }
    };

    if !managed {
        if supported || can_disable || !raw_levels.is_empty() || default_level.is_some() {
            return None;
        }
        return Some(ThinkingCapability {
            managed: false,
            supported: false,
            can_disable: false,
            default_level: None,
            levels: Vec::new(),
        });
    }

    if !supported {
        if !can_disable
            || !raw_levels.is_empty()
            || default_level.as_deref().is_some_and(|level| level != "off")
        {
            return None;
        }
        return Some(ThinkingCapability {
            managed: true,
            supported: false,
            can_disable: true,
            default_level: Some("off".to_string()),
            levels: Vec::new(),
        });
    }

    let mut levels = Vec::with_capacity(raw_levels.len());
    let mut last_rank = 0_u8;
    for item in raw_levels {
        let rank = item.get("value").and_then(Value::as_str).and_then(level_rank)?;
        let label = item
            .get("label")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())?
            .to_string();
        if rank <= last_rank {
            return None;
        }
        last_rank = rank;
        levels.push(ThinkingLevel {
            value: level_name(rank),
            label,
            rank,
        });
    }
    if levels.is_empty() {
        return None;
    }

    Some(ThinkingCapability {
        managed: true,
        supported: true,
        can_disable,
        default_level,
        levels,
    })
}

fn legacy_family(model: &str) -> &'static str {
    let model = model
        .rsplit('/')
        .next()
        .unwrap_or(model)
        .trim()
        .to_ascii_lowercase();
    let model = model.strip_suffix("-p").unwrap_or(&model);
    if model == "sn-deepseek-v4-1-flash-1017" {
        "named_effort"
    } else if ["sn-deepseek-", "deepseek-", "sn-doubao-", "doubao-"]
        .iter()
        .any(|prefix| model.starts_with(prefix))
    {
        "thinking"
    } else if model.starts_with("sn-glm-5-3") || model.starts_with("sn-kimi-k3") {
        "low_high"
    } else if model.starts_with("sn-sensenova-")
        || model.starts_with("sn-qwen4-")
        || model.starts_with("raccoon-")
    {
        "effort"
    } else {
        ""
    }
}

fn capability(model: &str, include_account: bool) -> Option<ThinkingCapability> {
    models::cached_thinking(model, include_account).and_then(|value| parse_capability(&value))
}

pub fn supported(model: &str) -> bool {
    if let Some(cap) = capability(model, false) {
        return cap.supported;
    }
    !legacy_family(model).is_empty()
}

fn pick_level_for_rank(target: u8, cap: Option<&ThinkingCapability>) -> &'static str {
    if let Some(cap) = cap {
        if !cap.levels.is_empty() {
            return cap
                .levels
                .iter()
                .find(|item| item.rank >= target)
                .or_else(|| cap.levels.last())
                .map(|item| item.value)
                .unwrap_or_else(|| level_name(target));
        }
    }
    level_name(target)
}

fn resolve_positive(input: &str, cap: Option<&ThinkingCapability>) -> Option<&'static str> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(rank) = level_rank(trimmed) {
        return Some(level_name(rank));
    }
    if let Some(cap) = cap {
        if let Some(found) = cap
            .levels
            .iter()
            .find(|item| item.label.eq_ignore_ascii_case(trimmed))
        {
            return Some(found.value);
        }
    }
    effort_target_rank(trimmed).map(|target| pick_level_for_rank(target, cap))
}

fn explicit(body: &Value) -> bool {
    [
        "raccoon_thinking_level",
        "reasoning_effort",
        "reasoningEffort",
        "reasoning",
        "thinking",
        "enable_thinking",
    ]
    .iter()
    .any(|key| body.get(*key).is_some_and(|value| !value.is_null()))
        || [
            "raccoon_thinking_level",
            "thinking",
            "reasoning_effort",
            "reasoningEffort",
            "reasoning",
            "enable_thinking",
        ]
        .iter()
        .any(|key| {
            body["extra_body"]
                .get(*key)
                .is_some_and(|value| !value.is_null())
        })
}

pub fn patch(level: &str, model: &str, body: &Value) -> Value {
    let cap = capability(model, false);
    patch_with(level, model, body, cap.as_ref())
}

fn patch_with(level: &str, model: &str, body: &Value, cap: Option<&ThinkingCapability>) -> Value {
    let skip = |reason: &str| json!({ "action": "skip", "reason": reason });
    if explicit(body) {
        return skip("客户端已指定思考参数，保留原值");
    }
    if let Some(cap) = cap {
        if !cap.managed {
            return patch_legacy(level, model, body);
        }
        if !cap.supported {
            return skip("该模型不支持思考档位");
        }
    }
    if off(level) {
        return skip("该模型不注入关闭思考或未确认的档位");
    }
    match resolve_positive(level, cap) {
        Some(mapped) => {
            json!({ "action": "set", "field": "raccoon_thinking_level", "value": mapped })
        }
        None => skip("该模型不注入关闭思考或未确认的档位"),
    }
}

fn patch_legacy(level: &str, model: &str, body: &Value) -> Value {
    let skip = |reason: &str| json!({ "action": "skip", "reason": reason });
    let Some(rank) = RANKED_EFFORTS
        .iter()
        .position(|effort| effort.eq_ignore_ascii_case(level.trim()))
    else {
        return skip("关闭思考或未知档位不注入绑定");
    };
    let (field, value) = match legacy_family(model) {
        "thinking" => {
            let mut extra = body["extra_body"].as_object().cloned().unwrap_or_default();
            extra.insert("thinking".into(), json!({ "type": "enabled" }));
            ("extra_body", Value::Object(extra))
        }
        "low_high" => (
            "reasoning_effort",
            json!(if rank <= 1 { "low" } else { "high" }),
        ),
        "effort" | "named_effort" => (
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

#[derive(Clone, Copy, PartialEq, Eq)]
enum ParsedLevel {
    Off,
    Level(&'static str),
}

fn parse_direct_raccoon_level(raw: &Value) -> Result<ParsedLevel> {
    let text = raw
        .as_str()
        .ok_or_else(|| Error::http(400, "小浣熊 raccoon_thinking_level 必须是字符串。"))?
        .trim();
    if text.eq_ignore_ascii_case("off") {
        Ok(ParsedLevel::Off)
    } else if let Some(rank) = level_rank(text) {
        Ok(ParsedLevel::Level(level_name(rank)))
    } else {
        Err(Error::http(
            400,
            "小浣熊不支持该 raccoon_thinking_level。可用值：off、level_1 到 level_5。",
        ))
    }
}

fn parse_effort_value(raw: &Value, cap: Option<&ThinkingCapability>) -> Result<ParsedLevel> {
    let text = raw
        .as_str()
        .ok_or_else(|| {
            Error::http(
                400,
                "小浣熊此模型不支持该思考档位。可用档位：minimal、low、medium、high、xhigh、max、ultra、level_1..level_5；关闭请用 off 或 none。",
            )
        })?
        .trim();
    if off(text) {
        return Ok(ParsedLevel::Off);
    }
    resolve_positive(text, cap).map(ParsedLevel::Level).ok_or_else(|| {
        Error::http(
            400,
            "小浣熊此模型不支持该思考档位。可用档位：minimal、low、medium、high、xhigh、max、ultra、level_1..level_5；关闭请用 off 或 none。",
        )
    })
}

fn take_extra(fields: &mut Map<String, Value>, key: &str) -> Option<Value> {
    fields
        .get_mut("extra_body")
        .and_then(Value::as_object_mut)
        .and_then(|extra| extra.remove(key))
}

fn parse_switch(thinking_val: Option<&Value>, enable_val: Option<&Value>) -> Result<Option<bool>> {
    let mut mode: Option<bool> = None;
    let mut merge = |next: bool| -> Result<()> {
        if mode.replace(next).is_some_and(|prev| prev != next) {
            return Err(Error::http(400, "小浣熊请求中的思考开关相互冲突。"));
        }
        Ok(())
    };
    if let Some(val) = thinking_val.filter(|v| !v.is_null()) {
        if let Some(kind) = val.get("type").and_then(Value::as_str) {
            if kind.eq_ignore_ascii_case("enabled") {
                merge(true)?;
            } else if kind.eq_ignore_ascii_case("disabled") {
                merge(false)?;
            }
        }
    }
    if let Some(val) = enable_val.filter(|v| !v.is_null()) {
        if let Some(flag) = val.as_bool() {
            merge(flag)?;
        }
    }
    Ok(mode)
}

fn extract_reasoning_effort(value: &Value) -> Option<Value> {
    if value.is_string() {
        Some(value.clone())
    } else if let Some(obj) = value.as_object() {
        obj.get("effort").filter(|v| !v.is_null()).cloned()
    } else {
        None
    }
}

pub fn normalize(body: &Value, model: &str) -> Result<Value> {
    let cap = capability(model, true);
    normalize_with(body, model, cap.as_ref())
}

fn normalize_with(body: &Value, model: &str, cap: Option<&ThinkingCapability>) -> Result<Value> {
    let mut body = body.clone();
    let fields = body
        .as_object_mut()
        .ok_or_else(|| Error::http(400, "小浣熊请求体必须是JSON对象"))?;
    if fields
        .get("extra_body")
        .is_some_and(|value| !value.is_null() && !value.is_object())
    {
        return Err(Error::http(400, "小浣熊extra_body必须是JSON对象"));
    }
    if cap.is_some_and(|c| !c.managed) {
        normalize_legacy(fields, model)?;
        return Ok(body);
    }
    normalize_managed(fields, cap)?;
    Ok(body)
}

fn normalize_managed(fields: &mut Map<String, Value>, cap: Option<&ThinkingCapability>) -> Result<()> {
    let mut direct_level: Option<ParsedLevel> = None;
    for raw in [
        fields.remove("raccoon_thinking_level"),
        take_extra(fields, "raccoon_thinking_level"),
    ]
    .into_iter()
    .flatten()
    .filter(|value| !value.is_null())
    {
        let parsed = parse_direct_raccoon_level(&raw)?;
        if direct_level
            .replace(parsed)
            .is_some_and(|prev| prev != parsed)
        {
            return Err(Error::http(
                400,
                "小浣熊请求指定了不同的思考档位，请只保留一个。",
            ));
        }
    }

    let mut effort_level: Option<ParsedLevel> = None;
    let mut effort_inputs = Vec::new();
    for key in ["reasoning_effort", "reasoningEffort"] {
        if let Some(v) = fields.remove(key).filter(|v| !v.is_null()) {
            effort_inputs.push(v);
        }
        if let Some(v) = take_extra(fields, key).filter(|v| !v.is_null()) {
            effort_inputs.push(v);
        }
    }
    for container_val in [fields.get("reasoning").cloned(), take_extra(fields, "reasoning")] {
        if let Some(val) = container_val.filter(|v| !v.is_null()) {
            if let Some(eff) = extract_reasoning_effort(&val) {
                effort_inputs.push(eff);
            }
        }
    }
    // 清理顶层 reasoning 思考控制字段（字符串或含 effort 的对象）
    if fields
        .get("reasoning")
        .is_some_and(|v| v.is_string() || v.is_object())
    {
        fields.remove("reasoning");
    }

    for raw in effort_inputs {
        let parsed = parse_effort_value(&raw, cap)?;
        if effort_level
            .replace(parsed)
            .is_some_and(|prev| prev != parsed)
        {
            return Err(Error::http(
                400,
                "小浣熊请求指定了不同的思考档位，请只保留一个。",
            ));
        }
    }

    let top_thinking = fields.remove("thinking");
    let extra_thinking = take_extra(fields, "thinking");
    let top_enable = fields.remove("enable_thinking");
    let extra_enable = take_extra(fields, "enable_thinking");

    let mut switch_mode: Option<bool> = None;
    for candidate in [
        parse_switch(top_thinking.as_ref(), top_enable.as_ref())?,
        parse_switch(extra_thinking.as_ref(), extra_enable.as_ref())?,
    ]
    .into_iter()
    .flatten()
    {
        if switch_mode
            .replace(candidate)
            .is_some_and(|prev| prev != candidate)
        {
            return Err(Error::http(400, "小浣熊请求中的思考开关相互冲突。"));
        }
    }

    // 清理后若 extra_body 变空则一并移除，避免发出冗余空对象。
    if fields
        .get("extra_body")
        .and_then(Value::as_object)
        .is_some_and(Map::is_empty)
    {
        fields.remove("extra_body");
    }

    // 冲突校验：开关与档位、直接档位与 effort 之间的开关方向冲突
    if let (Some(d), Some(e)) = (direct_level, effort_level) {
        if matches!(
            (d, e),
            (ParsedLevel::Off, ParsedLevel::Level(_)) | (ParsedLevel::Level(_), ParsedLevel::Off)
        ) {
            return Err(Error::http(400, "小浣熊请求中的思考开关与档位冲突。"));
        }
    }
    let effective_level = direct_level.or(effort_level);
    if let (Some(flag), Some(lvl)) = (switch_mode, effective_level) {
        if (!flag && matches!(lvl, ParsedLevel::Level(_)))
            || (flag && matches!(lvl, ParsedLevel::Off))
        {
            return Err(Error::http(400, "小浣熊请求中的思考开关与档位冲突。"));
        }
    }

    let final_level: Option<&'static str> = if let Some(direct) = direct_level {
        match direct {
            ParsedLevel::Off => match cap {
                Some(c) if !c.can_disable => Some("level_1"),
                _ => Some("off"),
            },
            ParsedLevel::Level(lvl) => {
                if cap.is_some_and(|c| !c.supported) {
                    None
                } else {
                    Some(lvl)
                }
            }
        }
    } else if let Some(effort) = effort_level {
        match effort {
            ParsedLevel::Off => cap.map(|c| if c.can_disable { "off" } else { "level_1" }),
            ParsedLevel::Level(lvl) => {
                if cap.is_some_and(|c| !c.supported) {
                    None
                } else {
                    Some(lvl)
                }
            }
        }
    } else if let Some(flag) = switch_mode {
        if flag {
            if cap.is_some_and(|c| !c.supported) {
                None
            } else {
                Some(pick_level_for_rank(3, cap))
            }
        } else {
            cap.map(|c| if c.can_disable { "off" } else { "level_1" })
        }
    } else {
        None
    };

    if let Some(level) = final_level {
        fields.insert("raccoon_thinking_level".into(), json!(level));
    }
    Ok(())
}

fn normalize_legacy(fields: &mut Map<String, Value>, model: &str) -> Result<()> {
    if !fields.contains_key("reasoning_effort") {
        if let Some(effort) = fields.remove("reasoningEffort") {
            fields.insert("reasoning_effort".into(), effort);
        }
    }
    match legacy_family(model) {
        "thinking" => {
            let explicit = fields
                .get("extra_body")
                .and_then(|extra| extra.get("thinking"))
                .filter(|value| !value.is_null())
                .or_else(|| fields.get("thinking").filter(|value| !value.is_null()))
                .cloned();
            let is_off = fields
                .get("reasoning_effort")
                .and_then(Value::as_str)
                .is_some_and(off);
            if let Some(thinking) =
                explicit.or_else(|| is_off.then(|| json!({ "type": "disabled" })))
            {
                if !fields.get("extra_body").is_some_and(Value::is_object) {
                    fields.insert("extra_body".into(), json!({}));
                }
                if let Some(extra) = fields.get_mut("extra_body").and_then(Value::as_object_mut) {
                    extra.insert("thinking".into(), thinking);
                }
                fields.remove("thinking");
                if is_off {
                    fields.remove("reasoning_effort");
                }
            }
        }
        "low_high" => {
            if fields
                .get("thinking")
                .is_some_and(|value| value["type"] == "disabled")
            {
                fields.remove("thinking");
                fields.insert("reasoning_effort".into(), json!("low"));
            } else if let Some(effort) = fields.get("reasoning_effort").and_then(Value::as_str) {
                let mapped = if off(effort)
                    || RANKED_EFFORTS
                        .iter()
                        .position(|item| item.eq_ignore_ascii_case(effort.trim()))
                        .is_some_and(|rank| rank <= 1)
                {
                    Some("low")
                } else if RANKED_EFFORTS
                    .iter()
                    .any(|item| item.eq_ignore_ascii_case(effort.trim()))
                {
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
    Ok(())
}

pub fn outbound(body: &Value) -> Value {
    if let Some(level) = body["raccoon_thinking_level"]
        .as_str()
        .map(str::trim)
        .filter(|text| !text.is_empty())
    {
        return json!(level);
    }
    if let Some(model) = body["model"]
        .as_str()
        .map(str::trim)
        .filter(|text| !text.is_empty())
    {
        let cap = capability(model, false);
        if let Ok(wire) = normalize_with(body, model, cap.as_ref()) {
            if let Some(level) = wire["raccoon_thinking_level"].as_str() {
                return json!(level);
            }
        }
    }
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

    const DEEPSEEK: &str = "sn-deepseek-v4-1-flash-1017";
    const GLM_FLASH: &str = "sn-glm-5-3-flash";
    const SENSENOVA_LITE: &str = "sn-sensenova-6-8-flash-lite";
    const SENSENOVA: &str = "sn-sensenova-6-8-flash";

    #[test]
    fn parses_live_catalog_shapes_and_rejects_invalid() {
        let three = json!({
            "managed": true,
            "supported": true,
            "can_disable": true,
            "display_levels": [
                { "value": "level_1", "label": "Minimal" },
                { "value": "level_3", "label": "Medium" },
                { "value": "level_5", "label": "Max" }
            ],
            "default_level": "off"
        });
        let norm = parse_catalog_thinking(&three).unwrap();
        assert_eq!(norm["canDisable"], true);
        assert_eq!(norm["defaultLevel"], "off");
        assert_eq!(norm["levels"].as_array().unwrap().len(), 3);

        let unmanaged = json!({
            "managed": false,
            "supported": false,
            "can_disable": false,
            "display_levels": []
        });
        assert_eq!(parse_capability(&unmanaged).unwrap().managed, false);

        assert!(parse_catalog_thinking(&json!({ "supported": true, "can_disable": true, "display_levels": [] })).is_none());
        assert!(parse_catalog_thinking(&json!({ "managed": "yes", "supported": true, "can_disable": true, "display_levels": [] })).is_none());
    }

    #[test]
    fn maps_efforts_across_three_four_and_five_level_models() {
        // 3-level toggleable (DeepSeek): [1, 3, 5], can_disable = true
        for (effort, expected) in [
            ("minimal", "level_1"),
            ("low", "level_3"),
            ("medium", "level_3"),
            ("high", "level_5"),
            ("xhigh", "level_5"),
            ("max", "level_5"),
            ("ultra", "level_5"),
            ("level_2", "level_2"),
        ] {
            let binding = patch(effort, DEEPSEEK, &json!({}));
            assert_eq!(
                binding,
                json!({ "action": "set", "field": "raccoon_thinking_level", "value": expected })
            );
            let wire = normalize(&json!({ "reasoning_effort": effort }), DEEPSEEK).unwrap();
            assert_eq!(wire, json!({ "raccoon_thinking_level": expected }));
            assert_eq!(
                outbound(&json!({ "model": DEEPSEEK, "reasoning_effort": effort })),
                expected
            );
        }

        // Pro -p suffix inherits exact same mapping
        let pro_wire = normalize(&json!({ "reasoning_effort": "high" }), "sn-deepseek-v4-1-flash-1017-p").unwrap();
        assert_eq!(pro_wire, json!({ "raccoon_thinking_level": "level_5" }));

        // 4-level toggleable (SenseNova-Lite): [1, 2, 4, 5]
        for (effort, expected) in [
            ("minimal", "level_1"),
            ("low", "level_2"),
            ("medium", "level_4"),
            ("high", "level_4"),
            ("max", "level_5"),
        ] {
            let wire = normalize(&json!({ "reasoning_effort": effort }), SENSENOVA_LITE).unwrap();
            assert_eq!(wire, json!({ "raccoon_thinking_level": expected }));
        }

        // 5-level locked (SenseNova): [1, 2, 3, 4, 5], can_disable = false
        for (effort, expected) in [
            ("minimal", "level_1"),
            ("low", "level_2"),
            ("medium", "level_3"),
            ("high", "level_4"),
            ("max", "level_5"),
        ] {
            let wire = normalize(&json!({ "reasoning_effort": effort }), SENSENOVA).unwrap();
            assert_eq!(wire, json!({ "raccoon_thinking_level": expected }));
        }
    }

    #[test]
    fn off_and_switches_respect_can_disable_and_strip_native_fields() {
        // DeepSeek can_disable = true -> off sends "off", thinking enabled sends "level_3"
        assert_eq!(
            normalize(&json!({ "reasoning_effort": "off" }), DEEPSEEK).unwrap(),
            json!({ "raccoon_thinking_level": "off" })
        );
        assert_eq!(
            normalize(&json!({ "thinking": { "type": "disabled" } }), DEEPSEEK).unwrap(),
            json!({ "raccoon_thinking_level": "off" })
        );
        assert_eq!(
            normalize(&json!({ "thinking": { "type": "enabled" } }), DEEPSEEK).unwrap(),
            json!({ "raccoon_thinking_level": "level_3" })
        );
        assert_eq!(
            normalize(&json!({ "enable_thinking": true }), DEEPSEEK).unwrap(),
            json!({ "raccoon_thinking_level": "level_3" })
        );

        // GLM-Flash can_disable = false -> off clamps to "level_1" so gateway never 400s
        assert_eq!(
            normalize(&json!({ "reasoning_effort": "none" }), GLM_FLASH).unwrap(),
            json!({ "raccoon_thinking_level": "level_1" })
        );
        assert_eq!(
            normalize(&json!({ "raccoon_thinking_level": "off" }), GLM_FLASH).unwrap(),
            json!({ "raccoon_thinking_level": "level_1" })
        );

        // Extra body non-thinking keys survive while native thinking keys are stripped
        let wire = normalize(
            &json!({ "extra_body": { "thinking": { "type": "enabled" }, "reasoningEffort": "Max", "keep": 1 } }),
            DEEPSEEK,
        )
        .unwrap();
        assert_eq!(
            wire,
            json!({ "raccoon_thinking_level": "level_5", "extra_body": { "keep": 1 } })
        );

        // Unknown model: positive effort maps 1..5, off omits field safely
        assert_eq!(
            normalize_with(&json!({ "reasoning_effort": "high" }), "future-model", None).unwrap(),
            json!({ "raccoon_thinking_level": "level_4" })
        );
        assert_eq!(
            normalize_with(&json!({ "reasoning_effort": "off" }), "future-model", None).unwrap(),
            json!({})
        );
    }

    #[test]
    fn rejects_invalid_and_conflicting_controls() {
        for body in [
            json!({ "reasoning_effort": "unknown" }),
            json!({ "raccoon_thinking_level": "level_9" }),
            json!({ "extra_body": { "reasoning_effort": 2 } }),
            json!({ "reasoning_effort": "max", "reasoningEffort": "minimal" }),
            json!({ "reasoning_effort": "off", "thinking": { "type": "enabled" } }),
            json!({ "raccoon_thinking_level": "off", "reasoning_effort": "high" }),
            json!({ "extra_body": "not-an-object" }),
        ] {
            assert_eq!(normalize(&body, DEEPSEEK).unwrap_err().status, Some(400));
        }
    }

    #[test]
    fn explicit_raccoon_level_preserved_and_skips_patch() {
        let body = json!({ "raccoon_thinking_level": "level_2" });
        assert_eq!(patch("high", DEEPSEEK, &body)["action"], "skip");
        assert_eq!(normalize(&body, DEEPSEEK).unwrap(), body);
        assert_eq!(outbound(&body), "level_2");
    }
}
