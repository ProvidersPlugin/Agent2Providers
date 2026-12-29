//! 国际 qwork 目录沿用原生基线的三静态项（非国际实测）：各 131072，无图片或思考声明。
//! 远程有值读真实值，缺省才保留 1024000 原生推断值；不将这份默认表宣传为国际已验证能力。
//! 所有 qwork 项均可展示，enable 是当前账号权益，不是展示开关；不把它当跨账号许可表。
use super::{context, endpoints, util};
use agent2api_wasm_sdk::{json, Error, Result, Value};

pub fn fallback() -> Vec<Value> {
    [
        ("pro", "高级"),
        ("flash", "标准"),
        ("qwen3.8-max-preview", "Qwen3.8-Max"),
    ]
    .into_iter()
    .map(|(key, id)| {
        let mut model = entry(id, id, key, false, false, endpoints::STATIC_CONTEXT);
        model["supportsReasoningEffort"] = json!(false);
        model["permissionKnown"] = json!(false);
        model["contextSource"] = json!("native_static_inferred");
        model["capabilityEvidence"] = json!("native_baseline_not_internationally_verified");
        model
    })
    .collect()
}
fn entry(id: &str, name: &str, key: &str, reasoning: bool, vision: bool, window: i64) -> Value {
    json!({ "id": id, "name": name, "upstreamKey": key, "providerId": endpoints::PROVIDER,
        "visibility": "shown", "reasoning": reasoning, "supportsReasoning": reasoning,
        "supportsImages": vision, "supportsToolCall": true, "efforts": [], "reasoningEffortLevels": [],
        "maxInputTokens": window, "maxOutputTokens": endpoints::MAX_OUTPUT, "isDefault": false, "kind": "chat",
        "config": { "key": key, "is_reasoning": reasoning, "is_vl": vision, "source": "system", "max_input_tokens": window } })
}
fn valid_name(value: &str) -> bool {
    !value.trim().is_empty() && value.len() <= 512 && !value.chars().any(char::is_control)
}
pub fn parse(payload: &Value) -> Result<Vec<Value>> {
    let payload = super::client::unwrap_data(payload);
    let rows = payload["qwork"]
        .as_array()
        .filter(|rows| rows.len() <= 2048)
        .ok_or_else(|| Error::http(502, "千问办公未返回有效 qwork 目录，已保留现有清单"))?;
    let mut models = Vec::new();
    let mut seen = Vec::new();
    let mut seen_keys = Vec::new();
    for row in rows {
        let key = util::text(row, &["key"]);
        let display = util::text(row, &["display_name"]);
        let id: String = display.chars().filter(|ch| !ch.is_whitespace()).collect();
        if !valid_name(&display)
            || !valid_name(&id)
            || key.is_empty()
            || !util::printable(&key, 256)
        {
            continue;
        }
        let lower = id.to_lowercase();
        if seen.contains(&lower) || seen_keys.contains(&key) {
            continue;
        }
        seen.push(lower);
        seen_keys.push(key.clone());
        let reasoning = util::truthy(&row["is_reasoning"]) || util::truthy(&row["thinking_config"]);
        let declared = util::integer(&row["max_input_tokens"]).filter(|value| *value > 0);
        // 基线当前无多档上下文；仍保留未来目录真实下发档位的既有解析，而非自己抬大窗口。
        let tiers = context::tiers(row);
        let tier_max = tiers
            .iter()
            .filter_map(|tier| tier["tokens"].as_i64())
            .max();
        let window = tier_max
            .or(declared)
            .unwrap_or(endpoints::REMOTE_CONTEXT_FALLBACK);
        let current = declared.unwrap_or_else(|| {
            tiers
                .iter()
                .find(|tier| tier["isDefault"] == true)
                .or_else(|| tiers.first())
                .and_then(|tier| tier["tokens"].as_i64())
                .unwrap_or(window)
        });
        let mut model = entry(
            &id,
            &display,
            &key,
            reasoning,
            util::truthy(&row["is_vl"]),
            window,
        );
        model["capabilityEvidence"] = json!("remote_catalog");
        model["permissionKnown"] = json!(row.get("enable").is_some_and(|value| !value.is_null()));
        model["accountEnabled"] = json!(util::truthy(&row["enable"]));
        model["config"]["channel"] = json!("cosy");
        model["contextSource"] = json!(if tier_max.is_some() {
            "remote_tiers"
        } else if declared.is_some() {
            "remote"
        } else {
            "native_default"
        });
        model["config"]["max_input_tokens"] = json!(current);
        let efforts = row
            .pointer("/thinking_config/enabled/efforts")
            .and_then(Value::as_object)
            .into_iter()
            .flat_map(|values| values.keys())
            .filter(|value| !value.is_empty() && util::printable(value, 64))
            .cloned()
            .collect::<Vec<_>>();
        model["supportsReasoningEffort"] = json!(!efforts.is_empty());
        model["efforts"] = json!(efforts);
        model["reasoningEffortLevels"] = json!(efforts);
        if let Some(price) = util::number(&row["price_factor"]).filter(|price| *price >= 0.0) {
            let text = format!("{price:.2}");
            let text = text.trim_end_matches('0').trim_end_matches('.');
            model["credits"] = json!(format!("x{text} credits"));
        }
        if let Some(source) = row["source"]
            .as_str()
            .filter(|value| !value.is_empty() && util::printable(value, 128))
        {
            model["config"]["source"] = json!(source);
        }
        if let Some(format) = row["format"]
            .as_str()
            .filter(|value| !value.is_empty() && util::printable(value, 64))
        {
            model["config"]["format"] = json!(format);
        }
        if let Some(maximum) = util::integer(&row["max_output_tokens"]).filter(|value| *value > 0) {
            model["maxOutputTokens"] = json!(maximum);
        }
        if let Some(thinking) = row.get("thinking_config").filter(|value| value.is_object()) {
            model["config"]["thinking_config"] = thinking.clone();
        }
        if !tiers.is_empty() {
            model["config"]["tiers"] = json!(tiers);
        }
        models.push(model);
    }
    if models.is_empty() && !rows.is_empty() {
        return Err(Error::http(502, "千问办公目录条目全部无效，已保留现有清单"));
    }
    Ok(models)
}

fn mode_display_name(row: &Value, key: &str) -> String {
    let direct = util::text(row, &["display_name", "displayName", "name"]);
    if !direct.is_empty() {
        return direct;
    }
    if let Some(names) = row
        .pointer("/i18n/display_name")
        .or_else(|| row.pointer("/i18n/displayName"))
        .and_then(Value::as_object)
    {
        for lang in ["en", "zh-CN", "zh", "zh-HK", "zh-TW", "ja", "pt-BR"] {
            if let Some(name) = names
                .get(lang)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|name| !name.is_empty())
            {
                return name.to_string();
            }
        }
        if let Some(name) = names
            .values()
            .filter_map(Value::as_str)
            .map(str::trim)
            .find(|name| !name.is_empty())
        {
            return name.to_string();
        }
    }
    key.to_string()
}

fn normalize_maas_format(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "" | "openai" | "openai/chat-completions" | "chat" => Some("openai/chat-completions"),
        "anthropic" | "anthropic/messages" | "messages" => Some("anthropic/messages"),
        "openai_responses" | "openai/responses" | "responses" => Some("openai/responses"),
        _ => None,
    }
}

fn resolve_maas_route(row: &Value, key: &str) -> Option<(&'static str, String, Option<i64>, Option<i64>)> {
    if let Some(routes) = row
        .pointer("/execution/routes")
        .and_then(Value::as_object)
    {
        let preferred = util::text(row, &["harness"]);
        let mut fallback = None;
        for (name, route) in routes {
            if !route.is_object() || route["enabled"] == false || route["enable"] == false {
                continue;
            }
            let harness = name.trim().to_ascii_lowercase();
            if matches!(harness.as_str(), "qoder-cli" | "cc" | "qo") {
                continue;
            }
            let raw_proto = util::text(route, &["apiProtocol", "api_protocol", "protocol", "format"]);
            let Some(format) = normalize_maas_format(&raw_proto) else {
                continue;
            };
            let upstream = util::text(route, &["modelId", "model_id", "model"]);
            let upstream = if upstream.is_empty() { key.to_string() } else { upstream };
            let ctx = util::integer(&route["limits"]["contextWindow"])
                .or_else(|| util::integer(&route["limits"]["context_window"]))
                .filter(|value| *value > 0);
            let max_out = util::integer(&route["limits"]["maxOutputTokens"])
                .or_else(|| util::integer(&route["limits"]["max_output_tokens"]))
                .filter(|value| *value > 0);
            let candidate = (format, upstream, ctx, max_out);
            if !preferred.is_empty() && preferred.eq_ignore_ascii_case(name) {
                return Some(candidate);
            }
            if fallback.is_none() {
                fallback = Some(candidate);
            }
        }
        return fallback;
    }

    let harness = util::text(row, &["harness"]).to_ascii_lowercase();
    if matches!(harness.as_str(), "qoder-cli" | "cc" | "qo") {
        return None;
    }
    if harness.is_empty() && key.starts_with("qwork-") {
        return None;
    }
    let raw_format = util::text(row, &["format"]);
    let format = normalize_maas_format(&raw_format)?;
    let model_id = util::text(row, &["model_id", "modelId"]);
    let upstream = if model_id.is_empty() { key.to_string() } else { model_id };
    Some((format, upstream, None, None))
}

fn push_effort(efforts: &mut Vec<String>, raw: &str) {
    let value = raw.trim();
    if !value.is_empty()
        && util::printable(value, 64)
        && !efforts
            .iter()
            .any(|existing| existing.eq_ignore_ascii_case(value))
    {
        efforts.push(value.to_string());
    }
}

fn extract_efforts(row: &Value) -> Vec<String> {
    let mut efforts = Vec::new();
    if let Some(levels) = row.pointer("/thinking_policy/levels").and_then(Value::as_object) {
        for spec in levels.values() {
            if let Some(effort) = spec.get("effort").and_then(Value::as_str) {
                push_effort(&mut efforts, effort);
            }
        }
    }
    if let Some(values) = row
        .pointer("/thinking_config/enabled/efforts")
        .and_then(Value::as_object)
    {
        for key in values.keys() {
            push_effort(&mut efforts, key);
        }
    }
    for pointer in [
        "/thinking_config/efforts",
        "/thinking_config/supported_efforts",
        "/thinking_config/levels",
        "/reasoning_efforts",
        "/reasoningEfforts",
    ] {
        if let Some(items) = row.pointer(pointer).and_then(Value::as_array) {
            for item in items {
                if let Some(value) = item.as_str() {
                    push_effort(&mut efforts, value);
                }
            }
        }
    }
    if efforts.is_empty() {
        for pointer in ["/thinking_config/effort", "/model_params/reasoning_effort"] {
            if let Some(value) = row.pointer(pointer).and_then(Value::as_str) {
                push_effort(&mut efforts, value);
            }
        }
    }
    efforts
}

fn is_generic_tier_label(name: &str) -> bool {
    matches!(
        name.trim().to_ascii_lowercase().as_str(),
        "standard" | "pro" | "flagship" | "auto" | "标准" | "高级" | "旗舰"
    )
}

/// 解析桌面端 `/api/desktop/chat-modes` 返回的真实 MaaS 模型列表。
pub fn parse_chat_modes(payload: &Value) -> Result<Vec<Value>> {
    let payload = super::client::unwrap_data(payload);
    let rows = payload["catalog"]
        .as_array()
        .or_else(|| payload.pointer("/scenes/qwork").and_then(Value::as_array))
        .filter(|rows| rows.len() <= 2048)
        .ok_or_else(|| Error::http(502, "千问办公桌面模型目录缺少有效 catalog 列表"))?;

    let mut models: Vec<Value> = Vec::new();
    let mut index_by_key: Vec<(String, usize)> = Vec::new();

    for row in rows {
        if !row.is_object() {
            continue;
        }
        if row["enable"] == false || row["enabled"] == false {
            continue;
        }
        let key = util::text(row, &["key"]);
        if key.is_empty() || !util::printable(&key, 256) || !valid_name(&key) {
            continue;
        }
        let Some((format, upstream, route_ctx, route_max_out)) = resolve_maas_route(row, &key) else {
            continue;
        };
        if upstream.is_empty() || !util::printable(&upstream, 256) {
            continue;
        }
        let display = mode_display_name(row, &key);
        if !valid_name(&display) {
            continue;
        }
        let key_lower = key.to_ascii_lowercase();
        if let Some((_, existing_idx)) = index_by_key.iter().find(|(seen, _)| seen == &key_lower) {
            let existing_name = models[*existing_idx]["name"].as_str().unwrap_or("");
            if is_generic_tier_label(existing_name) && !is_generic_tier_label(&display) {
                models[*existing_idx]["name"] = json!(display);
            }
            continue;
        }

        let reasoning = util::truthy(&row["is_reasoning"])
            || util::truthy(&row["isReasoning"])
            || util::truthy(&row["thinking_config"])
            || util::truthy(&row["thinking_policy"]);
        let vision = util::truthy(&row["is_vl"])
            || util::truthy(&row["isVl"])
            || util::truthy(&row["vision"]);
        let declared = route_ctx
            .or_else(|| util::integer(&row["max_input_tokens"]).filter(|value| *value > 0))
            .or_else(|| util::integer(&row["default_context_window"]).filter(|value| *value > 0));
        let tiers = context::tiers(row);
        let tier_max = tiers.iter().filter_map(|tier| tier["tokens"].as_i64()).max();
        let window = tier_max
            .or(declared)
            .unwrap_or(endpoints::REMOTE_CONTEXT_FALLBACK);
        let current = declared.unwrap_or_else(|| {
            tiers
                .iter()
                .find(|tier| tier["isDefault"] == true)
                .or_else(|| tiers.first())
                .and_then(|tier| tier["tokens"].as_i64())
                .unwrap_or(window)
        });
        let mut model = entry(&key, &display, &upstream, reasoning, vision, window);
        model["capabilityEvidence"] = json!("remote_chat_modes");
        model["permissionKnown"] = json!(row.get("enable").is_some_and(|value| !value.is_null()));
        model["accountEnabled"] = json!(true);
        model["contextSource"] = json!(if tier_max.is_some() {
            "remote_tiers"
        } else if declared.is_some() {
            "remote"
        } else {
            "native_default"
        });
        model["config"]["channel"] = json!("maas");
        model["config"]["format"] = json!(format);
        model["config"]["source"] = json!("chat_modes");
        model["config"]["max_input_tokens"] = json!(current);

        let efforts = extract_efforts(row);
        model["supportsReasoningEffort"] = json!(!efforts.is_empty());
        model["efforts"] = json!(efforts);
        model["reasoningEffortLevels"] = json!(efforts);

        if let Some(price) = util::number(&row["price_factor"]).filter(|price| *price >= 0.0) {
            let text = format!("{price:.2}");
            let text = text.trim_end_matches('0').trim_end_matches('.');
            model["credits"] = json!(format!("x{text} credits"));
        }
        if let Some(maximum) = route_max_out
            .or_else(|| util::integer(&row["max_output_tokens"]).filter(|value| *value > 0))
            .or_else(|| util::integer(&row["maxOutputTokens"]).filter(|value| *value > 0))
        {
            model["maxOutputTokens"] = json!(maximum);
        }
        if !tiers.is_empty() {
            model["config"]["tiers"] = json!(tiers);
        }

        let idx = models.len();
        models.push(model);
        index_by_key.push((key_lower, idx));
    }

    Ok(models)
}

/// 合并原 qwork 逻辑档与桌面 chat-modes 真实 MaaS 模型，保留逻辑档并按 id/upstreamKey 去重。
pub fn merge(qwork: Vec<Value>, maas: Vec<Value>) -> Vec<Value> {
    let mut merged = qwork;
    let mut seen_ids: Vec<String> = merged
        .iter()
        .filter_map(|model| model["id"].as_str().map(|value| value.to_ascii_lowercase()))
        .collect();
    let mut seen_keys: Vec<String> = merged
        .iter()
        .filter_map(|model| {
            model["upstreamKey"]
                .as_str()
                .map(|value| value.to_ascii_lowercase())
        })
        .collect();
    for model in maas {
        let id = model["id"].as_str().unwrap_or("").to_ascii_lowercase();
        let key = model["upstreamKey"]
            .as_str()
            .unwrap_or("")
            .to_ascii_lowercase();
        if id.is_empty() || seen_ids.contains(&id) || (!key.is_empty() && seen_keys.contains(&key)) {
            continue;
        }
        seen_ids.push(id);
        if !key.is_empty() {
            seen_keys.push(key);
        }
        merged.push(model);
    }
    merged
}
pub fn public(models: &[Value]) -> Vec<Value> {
    models
        .iter()
        .map(|model| {
            let mut model = model.clone();
            if let Some(fields) = model.as_object_mut() {
                for key in ["accountEnabled", "permissionKnown", "config"] {
                    fields.remove(key);
                }
            }
            model
        })
        .collect()
}
pub fn find(models: &[Value], name: &str) -> Option<Value> {
    let needle = name.trim();
    let compact_needle: String = needle.chars().filter(|ch| !ch.is_whitespace()).collect();
    for key in ["id", "name", "upstreamKey"] {
        if let Some(model) = models.iter().find(|model| {
            model[key]
                .as_str()
                .is_some_and(|value| value.trim().eq_ignore_ascii_case(needle))
        }) {
            return Some(model.clone());
        }
    }
    if !compact_needle.is_empty() {
        if let Some(model) = models.iter().find(|model| {
            model["name"].as_str().is_some_and(|value| {
                let compact: String = value.chars().filter(|ch| !ch.is_whitespace()).collect();
                compact.eq_ignore_ascii_case(&compact_needle)
            })
        }) {
            return Some(model.clone());
        }
    }
    None
}
