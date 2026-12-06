//! 上游原生 Chat：保留工具、多模态、思考及 usage 字段，不复制协议转换树。
//! max_tokens / max_completion_tokens >= 16 按思考档位或显式预算追加推理余量，并按 DeepSeek/GLM 硬上限裁剪；
//! 不剥参重试、不自动注入 thinking。
//! 必须收到真实 DONE；审核 finish_reason=content_filter 转失败，不把固定话术当成功。

use super::{account, client, credentials::Credentials, errors, util};
use agent2api_wasm_sdk::{self as sdk, json, protocol, sse::SseDecoder, Error, Result, Value};

const TINY_MAX_TOKENS: i64 = 16;
const SHORT_MAX_TOKENS: i64 = 1024;
const DEEPSEEK_MAX_TOKENS: i64 = 393_216;
const GLM_MAX_TOKENS: i64 = 131_072;

const ALLOWANCE_MINIMAL: i64 = 1_024;
const ALLOWANCE_SHORT_DEFAULT: i64 = 4_096;
const ALLOWANCE_LOW: i64 = 8_192;
const ALLOWANCE_MEDIUM: i64 = 16_384;
const ALLOWANCE_HIGH: i64 = 32_768;
const ALLOWANCE_MAX: i64 = 49_152;
const MAX_EXPLICIT_ALLOWANCE: i64 = 131_072;

fn is_disabled_label(value: &str) -> bool {
    matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "off" | "none" | "disabled"
    )
}

fn read_effort(body: &Value) -> Option<String> {
    for value in [
        &body["reasoning_effort"],
        &body["reasoningEffort"],
        &body["reasoning"]["effort"],
        &body["output_config"]["effort"],
        &body["thinking"]["level"],
        &body["thinking"]["effort"],
        &body["reasoning"],
        &body["thinking"],
    ] {
        if let Some(level) = value
            .as_str()
            .map(str::trim)
            .filter(|level| !level.is_empty())
        {
            return Some(level.to_ascii_lowercase());
        }
    }
    None
}

fn reasoning_disabled(body: &Value, effort: Option<&str>) -> bool {
    body["thinking"]["type"]
        .as_str()
        .is_some_and(is_disabled_label)
        || body.get("thinking").and_then(Value::as_bool) == Some(false)
        || body.get("enable_thinking").and_then(Value::as_bool) == Some(false)
        || body["chat_template_kwargs"]["enable_thinking"].as_bool() == Some(false)
        || body["reasoning"]["enabled"].as_bool() == Some(false)
        || effort.is_some_and(is_disabled_label)
}

fn thinking_enabled(body: &Value) -> bool {
    body["thinking"]["type"].as_str().is_some_and(|kind| {
        matches!(
            kind.trim().to_ascii_lowercase().as_str(),
            "enabled" | "adaptive"
        )
    }) || body.get("thinking").and_then(Value::as_bool) == Some(true)
        || body.get("enable_thinking").and_then(Value::as_bool) == Some(true)
        || body["chat_template_kwargs"]["enable_thinking"].as_bool() == Some(true)
        || body["reasoning"]["enabled"].as_bool() == Some(true)
}

fn explicit_budget(body: &Value) -> Option<i64> {
    [
        &body["thinking"]["budget_tokens"],
        &body["reasoning"]["max_tokens"],
    ]
    .iter()
    .find_map(|value| value.as_i64().filter(|budget| *budget > 0))
    .map(|budget| budget.min(MAX_EXPLICIT_ALLOWANCE))
}

fn effort_allowance(level: &str) -> i64 {
    match level {
        "minimal" => ALLOWANCE_MINIMAL,
        "light" | "low" => ALLOWANCE_LOW,
        "medium" => ALLOWANCE_MEDIUM,
        "high" => ALLOWANCE_HIGH,
        "xhigh" | "max" => ALLOWANCE_MAX,
        _ => ALLOWANCE_MEDIUM,
    }
}

fn reasoning_allowance(body: &Value, requested: i64) -> i64 {
    let effort = read_effort(body);
    if reasoning_disabled(body, effort.as_deref()) {
        return 0;
    }
    let from_effort = effort.as_deref().map(effort_allowance);
    let from_budget = explicit_budget(body);
    match (from_effort, from_budget) {
        (Some(effort), Some(budget)) => effort.max(budget),
        (Some(effort), None) => effort,
        (None, Some(budget)) => budget,
        (None, None) => {
            if thinking_enabled(body) {
                ALLOWANCE_HIGH
            } else if requested < SHORT_MAX_TOKENS {
                ALLOWANCE_SHORT_DEFAULT
            } else {
                ALLOWANCE_MEDIUM
            }
        }
    }
}

fn clamp_max_tokens(model: &str, tokens: i64) -> i64 {
    if model.contains("deepseek") {
        tokens.min(DEEPSEEK_MAX_TOKENS)
    } else if model.contains("glm") {
        tokens.min(GLM_MAX_TOKENS)
    } else {
        tokens
    }
}

fn prepare(body: &Value) -> Result<Value> {
    if !body.is_object() {
        return Err(Error::http(400, "OfficeAce 请求体必须是 JSON 对象"));
    }
    let mut body = body.clone();
    let model = body["model"]
        .as_str()
        .filter(|model| !model.trim().is_empty())
        .ok_or_else(|| Error::http(400, "OfficeAce 请求缺少模型名"))?
        .to_ascii_lowercase();
    body["stream"] = json!(true);
    for key in ["max_tokens", "max_completion_tokens"] {
        if let Some(requested) = body[key].as_i64() {
            if requested >= TINY_MAX_TOKENS {
                let allowance = reasoning_allowance(&body, requested);
                let raised = clamp_max_tokens(&model, requested.saturating_add(allowance));
                if raised != requested {
                    body[key] = json!(raised);
                }
            }
        }
    }
    if body.get("stream_options").is_none_or(Value::is_null) {
        body["stream_options"] = json!({});
    }
    let options = body["stream_options"]
        .as_object_mut()
        .ok_or_else(|| Error::http(400, "OfficeAce stream_options 必须是对象"))?;
    options.entry("include_usage").or_insert(json!(true));
    Ok(body)
}

pub fn forward(params: &Value) -> Result<()> {
    let (record, credential) = account::snapshot()?;
    let body = prepare(&params["body"])?;
    let model = body["model"].as_str().unwrap_or("");
    let mut response = client::model(
        "POST",
        "/v2/chat/completions",
        &credential,
        Some(&body),
        json!({ "accept": "*/*", "Chat-Id": util::random_hex(16)?, "Session-Id": util::random_hex(16)?, "lang": "en" }),
    )?;
    let json_response = response.header_values("content-type").iter().any(|value| {
        let mime = value
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        mime == "application/json" || mime.ends_with("+json")
    });
    if !(200..300).contains(&response.status) || json_response {
        let reply = client::read(response, false)?;
        return Err(errors::model_error(reply.status, &reply.value, &credential));
    }
    let mut converter = protocol::Converter::new("chat", model)?;
    let mut decoder = SseDecoder::default();
    let mut started = false;
    let result = (|| {
        let mut done = false;
        while let Some(bytes) = response.read()? {
            account::same_model(&record)?;
            let output = converter.push(&bytes)?;
            for event in decoder.push(&output)? {
                if done {
                    return Err(Error::http(502, "OfficeAce 结束标记后出现额外事件"));
                }
                done = emit(&event, &credential, &mut started)?;
            }
            if done {
                let tail = converter.finish()?;
                if !tail.is_empty() {
                    return Err(Error::http(502, "OfficeAce 结束事件后返回了额外内容"));
                }
                sdk::stream_bytes(b"data: [DONE]\n\n")?;
                return Ok(());
            }
        }
        // finish只能刷新真实结束事件；通用转换器会拒绝截断，绝不补成功DONE。
        account::same_model(&record)?;
        let tail = converter.finish()?;
        let mut events = decoder.push(&tail)?;
        events.extend(decoder.push(b"\n\n")?);
        for event in events {
            if done {
                return Err(Error::http(502, "OfficeAce 结束标记后出现额外事件"));
            }
            done = emit(&event, &credential, &mut started)?;
        }
        if !done {
            return Err(Error::http(
                502,
                "OfficeAce 响应提前结束，未收到完整结束标记",
            ));
        }
        sdk::stream_bytes(b"data: [DONE]\n\n")?;
        Ok(())
    })();
    if let Err(mut error) = result {
        error.message = errors::clean(&error.message, &credential.secrets());
        if started {
            sdk::stream_event(&json!({ "error": { "message": error.message,
            "status": error.status.unwrap_or(502), "code": error.code, "upstream_code": error.upstream_code,
            "credential_scope": error.credential_scope, "type": "upstream_error" } }))?;
        }
        return Err(error);
    }
    Ok(())
}

fn emit(event: &str, credential: &Credentials, started: &mut bool) -> Result<bool> {
    if event.trim() == "[DONE]" {
        if !*started {
            return Err(Error::http(502, "OfficeAce 未返回任何对话片段"));
        }
        return Ok(true);
    }
    let value: Value =
        serde_json::from_str(event).map_err(|_| Error::http(502, "OfficeAce 流式 JSON 无效"))?;
    if value.get("error").is_some_and(|error| !error.is_null()) || value.get("error_code").is_some()
    {
        let status = value["error"]["status"]
            .as_u64()
            .filter(|status| (400..600).contains(status))
            .unwrap_or(502) as u16;
        return Err(errors::model_error(status, &value, credential));
    }
    let choices = value["choices"]
        .as_array()
        .ok_or_else(|| Error::http(502, "OfficeAce 流式响应缺少 choices"))?;
    if choices
        .iter()
        .any(|choice| choice["finish_reason"] == "content_filter")
    {
        return Err(errors::model_error(
            400,
            &json!({ "providerCode": "officeace_content_filter" }),
            credential,
        ));
    }
    if !*started {
        sdk::stream_head(200)?;
        *started = true;
    }
    sdk::stream_event(&value)?;
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tiny_max_tokens_preserved_unchanged() {
        for tokens in [1, 8, 15] {
            let out = prepare(&json!({
                "model": "deepseek-v4.1-flash",
                "max_tokens": tokens,
                "reasoning_effort": "max"
            }))
            .expect("prepare");
            assert_eq!(out["max_tokens"], json!(tokens));
        }
        let out = prepare(&json!({
            "model": "glm-5.3",
            "max_completion_tokens": 12,
            "reasoning_effort": "high"
        }))
        .expect("prepare");
        assert_eq!(out["max_completion_tokens"], json!(12));
        assert!(out.get("max_tokens").is_none());
    }

    #[test]
    fn effort_levels_scale_reasoning_allowance() {
        let cases = [
            ("none", 4_096),
            ("off", 4_096),
            ("disabled", 4_096),
            ("minimal", 4_096 + ALLOWANCE_MINIMAL),
            ("low", 4_096 + ALLOWANCE_LOW),
            ("medium", 4_096 + ALLOWANCE_MEDIUM),
            ("high", 4_096 + ALLOWANCE_HIGH),
            ("xhigh", 4_096 + ALLOWANCE_MAX),
            ("max", 4_096 + ALLOWANCE_MAX),
            (" MAX ", 4_096 + ALLOWANCE_MAX),
        ];
        for (effort, expected) in cases {
            let out = prepare(&json!({
                "model": "oa-deepseek-v4.1-flash",
                "max_tokens": 4_096,
                "reasoning_effort": effort
            }))
            .expect("prepare");
            assert_eq!(
                out["max_tokens"],
                json!(expected),
                "unexpected max_tokens for effort={effort:?}"
            );
            assert_eq!(out["reasoning_effort"], json!(effort));
        }
    }

    #[test]
    fn default_unset_reasoning_adds_headroom_by_request_size() {
        let normal = prepare(&json!({
            "model": "deepseek-v4.1-flash",
            "max_tokens": 4_096
        }))
        .expect("prepare");
        assert_eq!(normal["max_tokens"], json!(4_096 + ALLOWANCE_MEDIUM));

        let short = prepare(&json!({
            "model": "deepseek-v4.1-flash",
            "max_tokens": 256
        }))
        .expect("prepare");
        assert_eq!(short["max_tokens"], json!(256 + ALLOWANCE_SHORT_DEFAULT));

        let omitted = prepare(&json!({
            "model": "deepseek-v4.1-flash"
        }))
        .expect("prepare");
        assert!(omitted.get("max_tokens").is_none());
        assert!(omitted.get("max_completion_tokens").is_none());
    }

    #[test]
    fn thinking_object_and_disable_flags_respected() {
        let disabled = prepare(&json!({
            "model": "deepseek-v4.1-flash",
            "max_tokens": 4_096,
            "thinking": { "type": "disabled", "budget_tokens": 20_000 }
        }))
        .expect("prepare");
        assert_eq!(disabled["max_tokens"], json!(4_096));

        let enable_false = prepare(&json!({
            "model": "glm-5.3",
            "max_tokens": 4_096,
            "enable_thinking": false
        }))
        .expect("prepare");
        assert_eq!(enable_false["max_tokens"], json!(4_096));

        let budgeted = prepare(&json!({
            "model": "deepseek-v4.1-flash",
            "max_tokens": 4_096,
            "thinking": { "type": "enabled", "budget_tokens": 20_000 }
        }))
        .expect("prepare");
        assert_eq!(budgeted["max_tokens"], json!(24_096));

        let enabled_without_budget = prepare(&json!({
            "model": "deepseek-v4.1-flash",
            "max_tokens": 4_096,
            "thinking": { "type": "enabled" }
        }))
        .expect("prepare");
        assert_eq!(
            enabled_without_budget["max_tokens"],
            json!(4_096 + ALLOWANCE_HIGH)
        );

        let combined = prepare(&json!({
            "model": "deepseek-v4.1-flash",
            "max_tokens": 4_096,
            "reasoning_effort": "max",
            "thinking": { "type": "enabled", "budget_tokens": 8_000 }
        }))
        .expect("prepare");
        assert_eq!(combined["max_tokens"], json!(4_096 + ALLOWANCE_MAX));
    }

    #[test]
    fn max_completion_tokens_and_model_ceilings_handled() {
        let responses_style = prepare(&json!({
            "model": "glm-5.3",
            "max_completion_tokens": 4_096,
            "reasoning": { "effort": "high" }
        }))
        .expect("prepare");
        assert_eq!(
            responses_style["max_completion_tokens"],
            json!(4_096 + ALLOWANCE_HIGH)
        );
        assert!(responses_style.get("max_tokens").is_none());

        let glm_capped = prepare(&json!({
            "model": "glm-5.3",
            "max_tokens": 100_000,
            "reasoning_effort": "max"
        }))
        .expect("prepare");
        assert_eq!(glm_capped["max_tokens"], json!(GLM_MAX_TOKENS));

        let deepseek_capped = prepare(&json!({
            "model": "deepseek-v4.1-flash",
            "max_tokens": 380_000,
            "reasoning_effort": "max"
        }))
        .expect("prepare");
        assert_eq!(deepseek_capped["max_tokens"], json!(DEEPSEEK_MAX_TOKENS));

        let disabled_still_clamped = prepare(&json!({
            "model": "glm-5.3",
            "max_tokens": 200_000,
            "reasoning_effort": "none"
        }))
        .expect("prepare");
        assert_eq!(disabled_still_clamped["max_tokens"], json!(GLM_MAX_TOKENS));

        let uncapped_other = prepare(&json!({
            "model": "kimi-k3",
            "max_tokens": 4_096,
            "reasoning_effort": "max"
        }))
        .expect("prepare");
        assert_eq!(uncapped_other["max_tokens"], json!(4_096 + ALLOWANCE_MAX));
    }
}
