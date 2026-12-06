//! session 拉取的真实目录按账号持久化，无内置模型。保留 protocol、倍率及能力位映射。
//! 实际目录按账号持久化，自动缓存10分钟，force绕过；合法空目录与读取失败分开。

use agent2api_wasm_sdk::{self as sdk, json, Error, Result, Value};

use super::{account, client, errors};

const TTL_MS: i64 = 600_000;

fn empty() -> Value {
    json!({ "models": [], "meta": { "remote": false, "refreshed_at": 0 } })
}

fn cached_raw() -> Result<Value> {
    let value = sdk::catalog::cached()?;
    Ok(if value["models"].is_array() && value["meta"].is_object() {
        value
    } else {
        empty()
    })
}

fn strip_video_models(mut value: Value) -> Value {
    if let Some(models) = value["models"].as_array_mut() {
        models.retain(|row| !is_video_generation(row));
    }
    value
}

pub fn cached() -> Result<Value> {
    Ok(strip_video_models(cached_raw()?))
}

pub fn list(params: &Value) -> Result<Value> {
    if params["account"].as_str().unwrap_or("").is_empty() {
        Ok(empty())
    } else {
        cached()
    }
}

fn outcome(mut list: Value, refreshed: bool, message: Option<String>) -> Value {
    list["refreshed"] = json!(refreshed);
    list["count"] = json!(list["models"].as_array().map(Vec::len).unwrap_or(0));
    if let Some(message) = message {
        list["message"] = json!(message);
    }
    list
}

struct ParsedCatalog {
    models: Vec<Value>,
    video_ids: Vec<String>,
}

fn parse_rows(payload: &Value) -> Result<ParsedCatalog> {
    let rows = payload
        .get("data")
        .and_then(Value::as_array)
        .or_else(|| payload.as_array())
        .ok_or_else(|| Error::http(502, "Loomy 模型目录格式无效（保留现有清单）"))?;
    let mut models = Vec::with_capacity(rows.len());
    let mut video_ids = Vec::new();
    let mut ids = std::collections::BTreeSet::new();
    for row in rows {
        let id = row
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .ok_or_else(|| Error::http(502, "Loomy 模型条目无效（保留现有清单）"))?;
        if id.len() > 512
            || id.chars().any(char::is_control)
            || !ids.insert(id.to_ascii_lowercase())
        {
            return Err(Error::http(502, "Loomy 模型标识无效或重复（保留现有清单）"));
        }
        // 主程序暂未提供视频生成协议，视频模型不混入对话/图片目录，避免被误识别为 chat。
        if is_video_generation(row) {
            video_ids.push(id.to_string());
            continue;
        }
        let item =
            map_entry(row).ok_or_else(|| Error::http(502, "Loomy 模型条目无效（保留现有清单）"))?;
        models.push(item);
    }
    Ok(ParsedCatalog { models, video_ids })
}

fn fetch_catalog(session: &str) -> Result<ParsedCatalog> {
    let payload = client::token_request("GET", "/api/v1/models", session, None, "模型目录查询")?;
    let code = errors::business_code(&payload);
    if !code.is_empty() {
        errors::ensure_success(&payload, "模型目录查询", session)?;
    }
    parse_rows(&payload)
}

pub fn fetch(session: &str) -> Result<Value> {
    Ok(sdk::catalog::refreshed(fetch_catalog(session)?.models))
}

pub fn refresh(params: &Value) -> Result<Value> {
    if params["account"].as_str().unwrap_or("").is_empty() {
        return Ok(outcome(empty(), false, None));
    }
    let record = account::current()?;
    let raw_previous = cached_raw()?;
    let had_stale_video = raw_previous["models"]
        .as_array()
        .is_some_and(|models| models.iter().any(is_video_generation));
    let previous = strip_video_models(raw_previous);
    let age = sdk::now().saturating_sub(previous["meta"]["refreshed_at"].as_i64().unwrap_or(0));
    if params["force"] != true
        && !had_stale_video
        && previous["models"].is_array()
        && previous["meta"]["remote"] == true
        && (0..TTL_MS).contains(&age)
    {
        account::ensure_current(&record)?;
        return Ok(outcome(previous, false, None));
    }
    let result = account::token(&record["secret"]).and_then(|session| fetch(&session));
    account::ensure_current(&record)?;
    match result {
        Ok(value) => Ok(value),
        Err(error) => Ok(outcome(previous, false, Some(error.message))),
    }
}

fn video_unsupported_error(model: &str) -> Error {
    Error::http(
        400,
        format!("Loomy 视频生成模型 '{model}' 暂不支持，当前仅支持对话与图片生成/编辑模型"),
    )
    .with_code("video_generation_unsupported")
}

pub fn entry(model: &str, session: &str) -> Result<Option<Value>> {
    let target = model.trim();
    if is_video_model_id(target) {
        return Err(video_unsupported_error(target));
    }
    let lookup = |models: &[Value]| {
        models
            .iter()
            .find(|entry| {
                entry["id"]
                    .as_str()
                    .is_some_and(|id| id.eq_ignore_ascii_case(target))
            })
            .cloned()
    };
    if let Some(value) = cached()?["models"].as_array().and_then(|rows| lookup(rows)) {
        return Ok(Some(value));
    }
    // 通用宿主一般已取得账号目录；缺项时在本次调用内拉取实际协议，不猜模型名。
    let parsed = fetch_catalog(session)?;
    if parsed
        .video_ids
        .iter()
        .any(|id| id.eq_ignore_ascii_case(target))
    {
        return Err(video_unsupported_error(target));
    }
    Ok(lookup(&parsed.models))
}

pub fn protocol(model: &str, session: &str) -> Result<String> {
    let entry = entry(model, session)?;
    if entry.as_ref().is_some_and(|entry| entry["kind"] == "image") {
        return Err(Error::http(400, "Loomy 图片模型请使用图片生成或编辑入口"));
    }
    Ok(entry
        .and_then(|entry| entry["protocol"].as_str().map(str::to_string))
        .unwrap_or_else(|| "openai".to_string()))
}

fn normalize_protocol(protocol: Option<&str>) -> &'static str {
    match protocol
        .map(str::trim)
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("anthropic" | "anthropic_messages") => "anthropic",
        _ => "openai",
    }
}

fn split_rate(name: &str) -> (String, Option<String>) {
    let trimmed = name.trim_end();
    let (body, inner) = if let Some(body) = trimmed.strip_suffix(')') {
        match body.rfind('(') {
            Some(open) => (&body[..open], body[open + 1..].trim()),
            None => return (name.into(), None),
        }
    } else if let Some(body) = trimmed.strip_suffix('）') {
        match body.rfind('（') {
            Some(open) => (&body[..open], body[open + '（'.len_utf8()..].trim()),
            None => return (name.into(), None),
        }
    } else {
        return (name.into(), None);
    };
    let Some(number) = inner.strip_prefix('x').or_else(|| inner.strip_prefix('X')) else {
        return (name.into(), None);
    };
    let number = number.trim();
    if number.is_empty()
        || !number.chars().any(|ch| ch.is_ascii_digit())
        || !number.chars().all(|ch| ch.is_ascii_digit() || ch == '.')
    {
        return (name.into(), None);
    }
    (
        if body.trim_end().is_empty() {
            name.into()
        } else {
            body.trim_end().to_string()
        },
        Some(format!("x{number}")),
    )
}

fn has_output_modality(row: &Value, modality: &str) -> bool {
    [
        row.get("output_modalities"),
        row.pointer("/capabilities/output_modalities"),
    ]
    .into_iter()
    .flatten()
    .filter_map(Value::as_array)
    .any(|items| {
        items.iter().any(|item| {
            item.as_str()
                .is_some_and(|text| text.trim().eq_ignore_ascii_case(modality))
        })
    })
}

fn is_video_model_id(id: &str) -> bool {
    let lower = id.trim().to_ascii_lowercase();
    lower == "seedance"
        || lower.starts_with("seedance-")
        || lower.starts_with("seedance_")
        || lower.starts_with("seedance.")
        || lower.contains("-seedance")
        || lower.contains("_seedance")
        || lower.contains("/seedance")
}

fn is_video_generation(row: &Value) -> bool {
    let is_video_tag = |key: &str| {
        row.get(key).and_then(Value::as_str).is_some_and(|text| {
            matches!(
                text.trim().to_ascii_lowercase().as_str(),
                "video"
                    | "video_generation"
                    | "video-generation"
                    | "text2video"
                    | "image2video"
                    | "t2v"
                    | "i2v"
            )
        })
    };
    let video_protocol = row.get("protocol").and_then(Value::as_str).is_some_and(|text| {
        let lower = text.trim().to_ascii_lowercase();
        matches!(lower.as_str(), "video" | "video_generation" | "video-generation")
            || lower.starts_with("video/")
            || lower.starts_with("video_")
    });
    is_video_tag("type")
        || is_video_tag("kind")
        || is_video_tag("model_type")
        || is_video_tag("category")
        || has_output_modality(row, "video")
        || row
            .pointer("/capabilities/video_generation")
            .and_then(Value::as_bool)
            == Some(true)
        || row.get("video_generation").and_then(Value::as_bool) == Some(true)
        || row
            .get("supports_video_generation")
            .and_then(Value::as_bool)
            == Some(true)
        || video_protocol
        || row.get("id").and_then(Value::as_str).is_some_and(is_video_model_id)
}

fn map_entry(row: &Value) -> Option<Value> {
    let id = row["id"].as_str()?.trim();
    if id.is_empty() {
        return None;
    }
    let raw_name = row["name"]
        .as_str()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .unwrap_or(id);
    let (name, rate) = split_rate(raw_name);
    let caps = row["capabilities"].as_object();
    let flag = |key: &str| {
        caps.and_then(|caps| caps.get(key))
            .and_then(Value::as_bool)
            .unwrap_or(false)
    };
    let modal = |kind: &str| {
        row["capabilities"]["input_modalities"]
            .as_array()
            .is_some_and(|items| {
                items.iter().any(|item| {
                    item.as_str()
                        .is_some_and(|text| text.eq_ignore_ascii_case(kind))
                })
            })
    };
    let image = row
        .get("type")
        .and_then(Value::as_str)
        .is_some_and(|value| value.trim().eq_ignore_ascii_case("image"))
        || has_output_modality(row, "image");
    let mut item = json!({ "id": id, "name": name,
        "protocol": normalize_protocol(row["protocol"].as_str()),
        "supportsToolCall": !image && (flag("function_calling") || caps.is_none()),
        "supportsReasoning": !image && (flag("reasoning") || id.to_ascii_lowercase().contains("spark-x")) });
    if image {
        item["kind"] = json!("image");
        item["output_modalities"] = json!(["image"]);
        item["supports_image_editing"] = json!(true);
        item["isDefault"] = json!(false);
    }
    if flag("reasoning")
        || row["reasoning_efforts"]
            .as_array()
            .is_some_and(|items| !items.is_empty())
    {
        let levels: Vec<Value> = row["reasoning_efforts"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|value| {
                value
                    .as_str()
                    .is_some_and(|value| matches!(value, "low" | "medium" | "high"))
            })
            .cloned()
            .collect();
        item["supportsReasoning"] = json!(!image);
        if !levels.is_empty() {
            item["reasoningEffortLevels"] = json!(levels);
        }
    }
    if flag("vision") || modal("image") {
        item["supportsImages"] = json!(true);
    }
    if modal("video") {
        item["supportsVideo"] = json!(true);
    }
    if let Some(rate) = rate {
        item["credits"] = json!(rate);
    }
    for (target, keys) in [
        (
            "maxInputTokens",
            &[
                "context_length",
                "context_window",
                "input_token_limit",
                "max_input_tokens",
                "maxInputTokens",
            ][..],
        ),
        (
            "maxOutputTokens",
            &[
                "max_output_tokens",
                "max_completion_tokens",
                "max_tokens",
                "maxOutputTokens",
            ][..],
        ),
    ] {
        if let Some(value) = keys
            .iter()
            .find_map(|key| row[*key].as_i64().filter(|value| *value > 0))
        {
            item[target] = json!(value);
        }
    }
    Some(item)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filters_video_generation_models_but_keeps_chat_video_input_and_images() {
        let payload = json!({
            "data": [
                {
                    "id": "seedance-2-5",
                    "name": "Seedance 2.5 (x8.0)",
                    "capabilities": { "input_modalities": ["text", "image", "video"] }
                },
                {
                    "id": "seedance-2-0",
                    "type": "video",
                    "capabilities": { "input_modalities": ["text", "image", "video"], "output_modalities": ["video"] }
                },
                {
                    "id": "seedance-2-0-fast",
                    "output_modalities": ["video", "audio"]
                },
                {
                    "id": "future-video-model",
                    "type": "video_generation"
                },
                {
                    "id": "doubao-seedream-5-lite",
                    "name": "Seedream 5 Lite",
                    "type": "image"
                },
                {
                    "id": "doubao-seed-2-0",
                    "name": "Doubao Seed 2.0",
                    "capabilities": { "function_calling": true, "input_modalities": ["text", "image", "video"] }
                },
                {
                    "id": "GLM-5.3-Flash",
                    "name": "GLM 5.3 Flash (x0.8)",
                    "capabilities": { "vision": true, "input_modalities": ["text", "image", "video"] }
                }
            ]
        });

        let parsed = parse_rows(&payload).unwrap();
        let ids: Vec<&str> = parsed
            .models
            .iter()
            .filter_map(|item| item["id"].as_str())
            .collect();
        assert_eq!(ids, vec!["doubao-seedream-5-lite", "doubao-seed-2-0", "GLM-5.3-Flash"]);
        assert_eq!(
            parsed.video_ids,
            vec!["seedance-2-5", "seedance-2-0", "seedance-2-0-fast", "future-video-model"]
        );
        assert_eq!(parsed.models[0]["kind"], "image");
        assert_eq!(parsed.models[1]["supportsVideo"], true);
        assert_eq!(parsed.models[2]["supportsVideo"], true);
        assert!(parsed.models[2].get("kind").is_none());
    }

    #[test]
    fn strip_video_models_removes_stale_cached_seedance_entries() {
        let stale = json!({
            "models": [
                { "id": "seedance-2-5", "supportsImages": true, "supportsVideo": true },
                { "id": "spark-x", "supportsReasoning": true },
                { "id": "doubao-seedream-5-lite", "kind": "image" }
            ],
            "meta": { "remote": true, "refreshed_at": 12345 }
        });
        let cleaned = strip_video_models(stale);
        let ids: Vec<&str> = cleaned["models"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|item| item["id"].as_str())
            .collect();
        assert_eq!(ids, vec!["spark-x", "doubao-seedream-5-lite"]);
    }

    #[test]
    fn duplicate_or_invalid_rows_still_fail() {
        let duplicate = json!({ "data": [{ "id": "seedance-2-5" }, { "id": "SEEDANCE-2-5" }] });
        assert!(parse_rows(&duplicate).is_err());

        let invalid = json!({ "data": [{ "id": "" }] });
        assert!(parse_rows(&invalid).is_err());
    }
}
