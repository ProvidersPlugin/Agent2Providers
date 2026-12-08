//! 生图提交可能扣费，仅发一次；任务轮询失败保留ID，不换账号或重新生成。
use agent2api_wasm_sdk::{self as sdk, images::Resource, json, Error, Result, Value};

use crate::{account, endpoints, token, util};

const MODELS: &[(&str, &str)] = &[
    ("gemini-nano-banana-2.1", "Nano Banana 2.1"),
    ("gpt-image-2.5", "GPT Image 2.5"),
    ("gpt-image-2", "GPT Image 2"),
    ("gemini-3-pro-image", "Gemini 3 Pro Image"),
    ("gemini-3-pro-image-preview", "Gemini 3 Pro Image Preview"),
];

/// 单次轮询超时。上游 `get_tool_task_result` 是长轮询：任务未完成时阻塞到出图
/// 完成才返回，提交响应里上游自己声明 `"timeout":300`。原值 12_000ms 远小于出图
/// 耗时（实测约 30 秒），会把成功的任务掐断并误判成「结果未确认」。
const POLL_TIMEOUT_MS: u64 = 300_000;
/// 宿主 `http.timeout.v1` 下限为 1000ms，收紧单次轮询超时时不低于该值。
const MIN_POLL_TIMEOUT_MS: u64 = 1_000;
const POLL_RETRY_DELAY_MS: u64 = 2_000;
const UNCERTAIN_REASON_LIMIT: usize = 160;
pub fn is_model(id: &str) -> bool {
    MODELS.iter().any(|(model, _)| *model == id)
}
pub fn models() -> Vec<Value> {
    MODELS.iter().map(|(id, name)| json!({ "id": id, "name": name, "kind": "image", "type": "image",
        "output_modalities": ["image"], "supportsImages": true, "catalogSource": "image_gen_reference" })).collect()
}
fn poll_timeout_ms(now: i64, deadline: i64) -> Option<u64> {
    let remaining = deadline.checked_sub(now)?;
    if remaining <= 0 {
        return None;
    }
    let remaining = u64::try_from(remaining).ok()?;
    Some(remaining.min(POLL_TIMEOUT_MS).max(MIN_POLL_TIMEOUT_MS))
}
fn can_wait_for_retry(now: i64, deadline: i64) -> bool {
    deadline.saturating_sub(now) > POLL_RETRY_DELAY_MS as i64
}
fn protected_tokens(current: &account::Snapshot) -> Vec<String> {
    current.access().map(|token| vec![token]).unwrap_or_default()
}
fn summarize_error(stage: &str, error: &Error, protected: &[String]) -> String {
    let mut detail = String::from(stage);
    let mut tags = Vec::new();
    if let Some(status) = error.status {
        tags.push(format!("HTTP {status}"));
    }
    if let Some(code) = error
        .code
        .as_deref()
        .map(str::trim)
        .filter(|code| !code.is_empty())
    {
        tags.push(code.to_string());
    }
    if !tags.is_empty() {
        detail.push('（');
        detail.push_str(&tags.join("/"));
        detail.push('）');
    }
    let message = util::safe_text(&error.message, protected, UNCERTAIN_REASON_LIMIT);
    let message = message.trim();
    if !message.is_empty() {
        detail.push('：');
        detail.push_str(message);
    }
    util::safe_text(&detail, protected, UNCERTAIN_REASON_LIMIT)
}
fn uncertain(id: Option<&str>, reason: Option<&str>, protected: &[String]) -> Error {
    let base = match id {
        Some(id) => format!(
            "科搭生图任务 {id} 的结果未确认，请到官方客户端查看；不会重新提交以免重复扣费"
        ),
        None => "科搭生图提交结果未确认，请到官方客户端核对；不会自动重新生成".into(),
    };
    let clean = reason
        .map(|text| util::safe_text(text, protected, UNCERTAIN_REASON_LIMIT))
        .map(|text| text.trim().to_string())
        .filter(|text| !text.is_empty());
    let message = match clean {
        Some(reason) => format!("{base}（原因：{reason}）"),
        None => base,
    };
    Error::http(502, message).with_code("codar_image_uncertain")
}

fn payload(body: &Value) -> Result<Value> {
    let fields = body
        .as_object()
        .ok_or_else(|| Error::http(400, "科搭图片请求必须是 JSON 对象"))?;
    if fields.keys().any(|key| {
        ![
            "model",
            "prompt",
            "size",
            "resolution",
            "n",
            "response_format",
            "output_format",
            "output_compression",
            "quality",
            "user",
            "stream",
            "partial_images",
            "image_urls",
            "mask_url",
        ]
        .contains(&key.as_str())
    }) {
        return Err(Error::http(
            400,
            "科搭此入口只接受官方图片生成参数，上传文件与其他参数尚未接入",
        ));
    }
    // 输出编码与压缩由宿主已有 image_output 处理，不发送给科搭图片工具。
    if body.get("output_format").is_some_and(|value| {
        !value.is_null() && !matches!(value.as_str(), Some("png" | "jpeg" | "webp"))
    }) || body.get("output_compression").is_some_and(|value| {
        !value.is_null()
            && (value.as_u64().is_none_or(|value| value > 100) || body["output_format"] != "jpeg")
    }) || body
        .get("quality")
        .is_some_and(|value| !value.is_null() && value != "auto")
        || body
            .get("user")
            .is_some_and(|value| !value.is_null() && !value.is_string())
        || body
            .get("stream")
            .is_some_and(|value| !value.is_null() && value != false)
        || body
            .get("partial_images")
            .is_some_and(|value| !value.is_null() && value.as_u64() != Some(0))
    {
        return Err(Error::http(
            400,
            "科搭仅支持非流式单图；质量请用 resolution，输出编码由主程序处理",
        ));
    }
    let model = body["model"].as_str().unwrap_or(MODELS[0].0);
    if body.get("response_format").is_some_and(|format| {
        !format.is_null() && !matches!(format.as_str(), Some("url" | "b64_json"))
    }) {
        return Err(Error::http(
            400,
            "科搭 response_format 只接受 url 或 b64_json",
        ));
    }
    if !is_model(model) {
        return Err(Error::http(400, "科搭生图模型不在支持清单内"));
    }
    let prompt = body["prompt"]
        .as_str()
        .map(str::trim)
        .filter(|prompt| !prompt.is_empty() && prompt.chars().count() <= 16000)
        .ok_or_else(|| Error::http(400, "请填写1至16000字的图片描述"))?;
    if body.get("n").is_some_and(|value| value.as_u64() != Some(1)) {
        return Err(Error::http(400, "科搭每次只生成一张图片"));
    }
    let resolution = body["resolution"]
        .as_str()
        .unwrap_or("1K")
        .to_ascii_uppercase();
    if !matches!(resolution.as_str(), "1K" | "2K" | "4K") {
        return Err(Error::http(400, "科搭图片分辨率支持1K、2K、4K"));
    }
    let size = match body["size"].as_str() {
        None | Some("auto") => "16:9",
        Some(size) => size,
    };
    if size.is_empty()
        || size.len() > 32
        || !size
            .bytes()
            .all(|byte| byte.is_ascii_digit() || b":xX".contains(&byte))
    {
        return Err(Error::http(400, "科搭图片尺寸请填写宽高比或宽x高"));
    }
    let mut args =
        json!({ "model": model, "prompt": prompt, "size": size, "resolution": resolution });
    if let Some(images) = body.get("image_urls") {
        let images = images
            .as_array()
            .filter(|images| images.len() <= 16)
            .ok_or_else(|| Error::http(400, "参考图链接最多16个"))?;
        for image in images {
            util::checked_url(
                image
                    .as_str()
                    .ok_or_else(|| Error::http(400, "参考图必须是HTTPS链接"))?,
            )?;
        }
        if !images.is_empty() {
            args["image_urls"] = json!(images);
        }
    }
    if let Some(mask) = body.get("mask_url").filter(|value| !value.is_null()) {
        if !matches!(model, "gpt-image-2" | "gpt-image-2.5")
            || args["image_urls"].as_array().is_none_or(Vec::is_empty)
        {
            return Err(Error::http(400, "遮罩只支持带参考图的GPT Image 2或2.5"));
        }
        util::checked_url(
            mask.as_str()
                .ok_or_else(|| Error::http(400, "遮罩必须是HTTPS链接"))?,
        )?;
        args["mask_url"] = mask.clone();
    }
    Ok(args)
}

fn tool(current: &account::Snapshot, name: &str, arguments: Value, timeout: u64) -> Result<Value> {
    let reply = current.request(
        "POST",
        endpoints::ACCOUNT,
        endpoints::RESEARCH,
        Some(&json!({
            "tool_name": name, "username": current.secret["username"], "arguments": arguments,
        })),
        timeout,
    )?;
    if util::number(&reply["code"]) != Some(200.0) || !reply["data"].is_object() {
        return Err(Error::http(502, "科搭图片工具未返回有效结果"));
    }
    Ok(reply["data"].clone())
}

pub fn generate(params: &Value) -> Result<Value> {
    let body = payload(&params["body"])?;
    // 参考图也须走宿主已有限制的公网图片资源服务，不带本家凭据访问链接。
    let mut references = std::collections::HashSet::new();
    for url in body["image_urls"]
        .as_array()
        .into_iter()
        .flatten()
        .chain(body.get("mask_url").into_iter())
    {
        let raw = url
            .as_str()
            .ok_or_else(|| Error::http(400, "参考图片必须是 HTTPS 链接"))?;
        if references.insert(raw.to_string()) {
            Resource::fetch_public(raw)?.remove()?;
        }
    }
    token::ensure(false)?;
    let current = account::current()?;
    current.verify()?;
    let protected = protected_tokens(&current);
    let reply = tool(&current, "image_gen", body, 20_000).map_err(|error| {
        if error
            .status
            .is_some_and(|status| (400..500).contains(&status))
        {
            error
        } else {
            let reason = summarize_error("提交请求失败", &error, &protected);
            uncertain(None, Some(&reason), &protected)
        }
    })?;
    let id = reply["task_id"]
        .as_str()
        .or_else(|| reply["result"].as_str())
        .filter(|id| {
            !id.is_empty()
                && id.len() <= 128
                && id
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"_-".contains(&byte))
        })
        .ok_or_else(|| uncertain(None, Some("提交响应缺少有效任务标识"), &protected))?
        .to_string();
    let deadline = util::now()?.saturating_add(POLL_TIMEOUT_MS as i64);
    // 只读轮询失败（超时/瞬时网络错误）时重试，而不是立刻判「结果未确认」。
    // 重试的是 get_tool_task_result，不会重新提交生图，所以不会重复扣费；
    // 上游是长轮询，偶发超时属于正常现象，不应放弃一个可能已成功的任务。
    let mut transient_failures = 0u32;
    let mut last_status: Option<String> = None;
    const MAX_TRANSIENT_FAILURES: u32 = 5;
    loop {
        let Some(timeout) = poll_timeout_ms(util::now()?, deadline) else {
            break;
        };
        current.unchanged()?;
        let reply = match tool(
            &current,
            "get_tool_task_result",
            json!({ "task_id": id }),
            timeout,
        ) {
            Ok(reply) => reply,
            Err(error) => {
                // 账号级错误（令牌失效、被限流）立即中止，不必空转。
                if error
                    .status
                    .is_some_and(|status| (400..500).contains(&status))
                {
                    let reason = summarize_error("轮询收到客户端或账号错误", &error, &protected);
                    return Err(uncertain(Some(&id), Some(&reason), &protected));
                }
                transient_failures += 1;
                if transient_failures > MAX_TRANSIENT_FAILURES {
                    let reason = summarize_error(
                        &format!("轮询连续失败 {transient_failures} 次"),
                        &error,
                        &protected,
                    );
                    return Err(uncertain(Some(&id), Some(&reason), &protected));
                }
                if !can_wait_for_retry(util::now()?, deadline) {
                    let reason = summarize_error("轮询失败且已达总等待时限", &error, &protected);
                    return Err(uncertain(Some(&id), Some(&reason), &protected));
                }
                sdk::sleep(POLL_RETRY_DELAY_MS)?;
                continue;
            }
        };
        transient_failures = 0;
        let result = &reply["result"];
        match result["status"]
            .as_str()
            .unwrap_or("")
            .to_ascii_lowercase()
            .as_str()
        {
            "succeeded" => {
                let raw_url = result["url"].as_str().ok_or_else(|| {
                    uncertain(Some(&id), Some("上游返回 succeeded 但缺少图片链接"), &protected)
                })?;
                let url = util::checked_url(raw_url).map_err(|error| {
                    let reason = summarize_error("出图链接校验失败", &error, &protected);
                    uncertain(Some(&id), Some(&reason), &protected)
                })?;
                let image = Resource::fetch_public(url.as_str())
                    .and_then(Resource::image_result)
                    .map_err(|error| {
                        let reason = summarize_error("下载生成图片失败", &error, &protected);
                        uncertain(Some(&id), Some(&reason), &protected)
                    })?;
                current.unchanged()?;
                return Ok(
                    json!({ "created": util::now()? / 1000, "data": [image], "taskId": id }),
                );
            }
            status @ ("queued" | "pending" | "processing" | "running" | "submitted" | "in_progress") => {
                last_status = Some(status.to_string());
                if !can_wait_for_retry(util::now()?, deadline) {
                    break;
                }
                sdk::sleep(POLL_RETRY_DELAY_MS)?;
            }
            "failed" | "error" | "canceled" | "cancelled" | "expired" | "timeout" | "timed_out" => {
                return Err(Error::http(
                    502,
                    format!(
                        "科搭生图失败：{}",
                        util::safe_text(
                            &util::text(result, &["error", "message"]),
                            &protected,
                            300
                        )
                    ),
                )
                .with_code("codar_image_failed"));
            }
            other => {
                let raw_status = result["status"]
                    .as_str()
                    .map(str::trim)
                    .filter(|text| !text.is_empty())
                    .unwrap_or(if other.is_empty() { "<空>" } else { other });
                let reason = format!("上游返回未知任务状态：{raw_status}");
                return Err(uncertain(Some(&id), Some(&reason), &protected));
            }
        }
    }
    let reason = match last_status.as_deref() {
        Some(status) => format!("超过总等待时限（最后状态：{status}）"),
        None => "超过总等待时限".into(),
    };
    Err(uncertain(Some(&id), Some(&reason), &protected))
}

#[cfg(test)]
mod tests {
    use super::{
        can_wait_for_retry, poll_timeout_ms, summarize_error, uncertain, MIN_POLL_TIMEOUT_MS,
        POLL_RETRY_DELAY_MS, POLL_TIMEOUT_MS, UNCERTAIN_REASON_LIMIT,
    };
    use agent2api_wasm_sdk::Error;

    #[test]
    fn poll_timeout_clamps_to_remaining_deadline_and_stops_at_expiry() {
        let deadline = 500_000_i64;
        assert_eq!(poll_timeout_ms(100_000, deadline), Some(POLL_TIMEOUT_MS));
        assert_eq!(poll_timeout_ms(200_000, deadline), Some(POLL_TIMEOUT_MS));
        assert_eq!(poll_timeout_ms(450_000, deadline), Some(50_000));
        assert_eq!(poll_timeout_ms(499_500, deadline), Some(MIN_POLL_TIMEOUT_MS));
        assert_eq!(poll_timeout_ms(500_000, deadline), None);
        assert_eq!(poll_timeout_ms(500_001, deadline), None);
    }

    #[test]
    fn retry_sleep_is_skipped_when_remaining_time_cannot_cover_delay() {
        let deadline = 500_000_i64;
        assert!(can_wait_for_retry(
            deadline - POLL_RETRY_DELAY_MS as i64 - 1,
            deadline
        ));
        assert!(!can_wait_for_retry(
            deadline - POLL_RETRY_DELAY_MS as i64,
            deadline
        ));
        assert!(!can_wait_for_retry(deadline - 500, deadline));
        assert!(!can_wait_for_retry(deadline, deadline));
        assert!(!can_wait_for_retry(deadline + 1_000, deadline));
    }

    #[test]
    fn uncertain_preserves_502_code_and_redacts_brief_reason() {
        let secret = "secret-codar-token-abcdef".to_string();
        let jwt = "eyJhbGciOiJIUzI1NiJ9.eyJ1c2VyIjoidGVzdCJ9.sig123456";
        let err = Error::http(429, format!("限流，令牌 {secret} 与 {jwt}"))
            .with_code("codar_quota_limited");
        let reason = summarize_error("轮询收到客户端或账号错误", &err, std::slice::from_ref(&secret));
        let wrapped = uncertain(Some("task_123"), Some(&reason), std::slice::from_ref(&secret));
        assert_eq!(wrapped.status, Some(502));
        assert_eq!(wrapped.code.as_deref(), Some("codar_image_uncertain"));
        assert!(wrapped.message.contains("task_123"));
        assert!(wrapped.message.contains("HTTP 429/codar_quota_limited"));
        assert!(!wrapped.message.contains(&secret));
        assert!(!wrapped.message.contains("eyJhbGci"));
        assert!(wrapped.message.contains("[已隐藏]"));
        assert!(wrapped.message.contains("[令牌已隐藏]"));
    }

    #[test]
    fn uncertain_truncates_long_reason_and_handles_missing_reason() {
        let long_reason = "x".repeat(400);
        let wrapped = uncertain(None, Some(&long_reason), &[]);
        assert_eq!(wrapped.status, Some(502));
        assert_eq!(wrapped.code.as_deref(), Some("codar_image_uncertain"));
        let start = wrapped.message.find("（原因：").unwrap_or(0);
        let tail = &wrapped.message[start..];
        let reason_len = tail
            .trim_start_matches("（原因：")
            .trim_end_matches('）')
            .chars()
            .count();
        assert_eq!(reason_len, UNCERTAIN_REASON_LIMIT);

        let plain = uncertain(Some("t1"), None, &[]);
        assert_eq!(plain.status, Some(502));
        assert_eq!(plain.code.as_deref(), Some("codar_image_uncertain"));
        assert!(!plain.message.contains("（原因："));
    }
}
