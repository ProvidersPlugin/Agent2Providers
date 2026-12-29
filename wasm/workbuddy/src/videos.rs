//! WorkBuddy 视频生成协议（对齐 wb_proxy 的 wb_media.py / wb_media_client.py）。
//! 提交：POST /v2/videos/generations；查询：POST /v2/videos/tasks {task_id}。
//! 只做协议与参数校验；异步任务表与下载由主程序持有。
use super::{catalog, errors, headers, network, session};
use agent2api_wasm_sdk::images::Resource;
use agent2api_wasm_sdk::{self as sdk, json, Error, Result, Value};
use base64::Engine;

const DEFAULT_SECONDS: i64 = 5;
const DEFAULT_ASPECT_RATIO: &str = "16:9";
const ASPECT_RATIOS: [&str; 3] = ["16:9", "9:16", "1:1"];
const PROMPT_LIMIT_DEFAULT: usize = 2500;
const MAX_INPUT_IMAGE_BYTES: usize = 8 * 1024 * 1024;

fn invalid(message: &str) -> Error {
    Error::http(400, message)
}
fn uncertain(message: &str) -> Error {
    Error::http(502, message).with_code("video_output_uncertain")
}
fn as_string(value: &Value) -> Option<String> {
    value
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}
fn coerce_seconds(value: &Value) -> Option<i64> {
    if value.is_boolean() {
        return None;
    }
    if let Some(text) = value.as_str() {
        let number: f64 = text.trim().parse().ok()?;
        return (number.is_finite() && number.fract() == 0.0).then_some(number as i64);
    }
    let number = value.as_f64()?;
    (number.is_finite() && number.fract() == 0.0).then_some(number as i64)
}

pub fn capabilities() -> Value {
    json!({ "generation": true, "image_to_video": true })
}

fn parse_size(size: &str) -> Option<(i64, i64)> {
    let (w, h) = size.trim().split_once(['x', 'X', '×', '*'])?;
    let width: i64 = w.trim().parse().ok()?;
    let height: i64 = h.trim().parse().ok()?;
    (width >= 16 && height >= 16).then_some((width, height))
}

fn size_to_resolution(size: &str, generations: &[Value]) -> Option<String> {
    let (width, height) = parse_size(size)?;
    let short = width.min(height);
    let ladder = [
        ("480P", 480_i64),
        ("720P", 720),
        ("768P", 768),
        ("1080P", 1080),
        ("2K", 1440),
        ("1440P", 1440),
        ("4K", 2160),
    ];
    let mut best: Option<(i64, String)> = None;
    for name in generations {
        let Some(name) = name.as_str() else { continue };
        let Some(pixels) = ladder
            .iter()
            .find(|(label, _)| label.eq_ignore_ascii_case(name))
            .map(|(_, pixels)| *pixels)
        else {
            continue;
        };
        if pixels <= short && best.as_ref().is_none_or(|(top, _)| pixels > *top) {
            best = Some((pixels, name.to_string()));
        }
    }
    best.map(|(_, name)| name)
}

fn aspect_ratio_from_size(size: &str) -> &'static str {
    let Some((width, height)) = parse_size(size) else {
        return DEFAULT_ASPECT_RATIO;
    };
    if width > height {
        "16:9"
    } else if width < height {
        "9:16"
    } else {
        "1:1"
    }
}

fn decode_data_url_len(text: &str) -> Option<usize> {
    let (_, payload) = text.split_once(',')?;
    let body = payload.trim();
    if body.is_empty() {
        return None;
    }
    let padding = body.bytes().filter(|b| *b == b'=').count();
    Some((body.len() * 3 / 4).saturating_sub(padding))
}

fn sniff_mime(bytes: &[u8]) -> &'static str {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        "image/png"
    } else if bytes.starts_with(b"\xff\xd8\xff") {
        "image/jpeg"
    } else if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP".as_slice()) {
        "image/webp"
    } else {
        "image/png"
    }
}

fn resolve_image(value: &Value, label: &str) -> Result<String> {
    let text = as_string(value).ok_or_else(|| invalid(&format!("{label}不能为空")))?;
    let lower = text.to_ascii_lowercase();
    if lower.starts_with("data:") {
        if !lower.starts_with("data:image/") || !lower.contains(";base64,") {
            return Err(invalid(&format!(
                "{label}必须是 data:image/*;base64,... 或公网 https URL"
            )));
        }
        let size = decode_data_url_len(&text).unwrap_or(0);
        if size == 0 {
            return Err(invalid(&format!("{label}的 data URL 解不出内容")));
        }
        if size > MAX_INPUT_IMAGE_BYTES {
            return Err(invalid(&format!(
                "{label} {:.1} MB 超过 {} MB 上限",
                size as f64 / 1048576.0,
                MAX_INPUT_IMAGE_BYTES / 1048576
            )));
        }
        return Ok(text);
    }
    if lower.starts_with("https://") {
        let resource = Resource::fetch_public(&text)
            .map_err(|_| invalid(&format!("{label}公网地址不可访问或不是图片")))?;
        let mut bytes = Vec::new();
        let mut offset = 0usize;
        loop {
            let chunk = resource
                .read(offset)
                .map_err(|_| invalid(&format!("{label}读取失败")))?;
            if chunk.is_empty() {
                break;
            }
            offset += chunk.len();
            if offset > MAX_INPUT_IMAGE_BYTES {
                return Err(invalid(&format!("{label}超过 8 MB 上限")));
            }
            bytes.extend_from_slice(&chunk);
            if chunk.len() < 64 * 1024 {
                break;
            }
        }
        if bytes.is_empty() {
            return Err(invalid(&format!("{label}读取为空")));
        }
        let mime = sniff_mime(&bytes);
        return Ok(format!(
            "data:{mime};base64,{}",
            base64::engine::general_purpose::STANDARD.encode(&bytes)
        ));
    }
    Err(invalid(&format!(
        "{label}只接受 data:image/*;base64,... 或公网 https URL"
    )))
}

fn reference_urls(request: &Value, key: &str, inner: &str, label: &str, limit: Option<i64>) -> Result<Vec<Value>> {
    let raw = request.get(key).or_else(|| if key == "reference_images" { request.get("images") } else { None });
    let Some(raw) = raw.filter(|v| !v.is_null()) else {
        return Ok(Vec::new());
    };
    let items = if let Some(text) = raw.as_str() {
        vec![json!(text)]
    } else if let Some(list) = raw.as_array() {
        list.clone()
    } else {
        return Err(invalid(&format!("{key} 要是数组")));
    };
    let urls: Vec<String> = items
        .iter()
        .filter_map(|item| {
            item.as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .or_else(|| {
                    item.get(inner)
                        .or_else(|| item.get("url"))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                })
        })
        .collect();
    if let Some(limit) = limit {
        if urls.len() as i64 > limit {
            return Err(invalid(&format!(
                "该模型最多 {limit} 个{label}（给定 {} 个）",
                urls.len()
            )));
        }
    }
    if key == "reference_images" {
        return urls
            .iter()
            .map(|url| resolve_image(&json!(url), label).map(|url| json!({ inner: url })))
            .collect();
    }
    for url in &urls {
        let lower = url.to_ascii_lowercase();
        if lower.starts_with("data:") {
            return Err(invalid(&format!(
                "插件暂不支持内联 data URL 的{label}，请改用公网 https URL"
            )));
        }
        if !lower.starts_with("https://") {
            return Err(invalid(&format!("{label}只接受公网 https URL")));
        }
    }
    Ok(urls
        .into_iter()
        .map(|url| json!({ inner: url }))
        .collect())
}

fn validate_and_build(
    model: &str,
    request: &Value,
    generation: &Value,
) -> Result<Value> {
    if !request.is_object() {
        return Err(invalid("请求体必须是 JSON 对象"));
    }
    let prompt = as_string(&request["prompt"]).ok_or_else(|| invalid("prompt 必填，且必须是非空字符串"))?;
    let limit = generation["maxPromptLength"]
        .as_i64()
        .filter(|n| *n > 0)
        .unwrap_or(PROMPT_LIMIT_DEFAULT as i64) as usize;
    if prompt.chars().count() > limit {
        return Err(invalid(&format!("prompt 不能超过 {limit} 字符（该模型的 maxPromptLength）")));
    }
    let negative = request["negative_prompt"].as_str().unwrap_or("");
    if negative.chars().count() > limit {
        return Err(invalid(&format!(
            "negative_prompt 不能超过 {limit} 字符（该模型的 maxPromptLength）"
        )));
    }

    let image_raw = request.get("image").filter(|v| !v.is_null());
    let input_ref = request.get("input_reference").filter(|v| !v.is_null());
    let last_image = request.get("last_image").filter(|v| !v.is_null());
    let mut image_url = None;
    if let Some(value) = image_raw.or(input_ref) {
        image_url = Some(resolve_image(value, "输入图")?);
    }
    let mut last_image_url = None;
    if let Some(value) = last_image {
        last_image_url = Some(resolve_image(value, "尾帧图")?);
    }

    let reference_images = reference_urls(
        request,
        "reference_images",
        "image_url",
        "参考图",
        generation["maxReferenceImages"].as_i64(),
    )?;
    let reference_videos = reference_urls(
        request,
        "reference_videos",
        "video_url",
        "参考视频",
        generation["maxReferenceVideos"].as_i64(),
    )?;
    let reference_audios = reference_urls(
        request,
        "reference_audios",
        "audio_url",
        "参考音频",
        generation["maxReferenceAudios"].as_i64(),
    )?;
    let has_image = image_url.is_some() || !reference_images.is_empty();
    let ref_count = reference_images.len() + reference_videos.len() + reference_audios.len();
    if let Some(total_cap) = generation["maxReferenceMaterials"].as_i64() {
        if ref_count as i64 > total_cap {
            return Err(invalid(&format!(
                "参考素材合计最多 {total_cap} 个（给定 {ref_count} 个）"
            )));
        }
    }
    let has_frame = image_url.is_some() || last_image_url.is_some();
    if has_frame && generation["framesExclusiveWithReferenceMaterials"].as_bool() == Some(true) && ref_count > 0 {
        return Err(invalid("该模型的首/尾帧与参考素材互斥，不要同时提供"));
    }
    if generation["allowMixedReferenceMaterials"].as_bool() != Some(true)
        && [reference_images.len(), reference_videos.len(), reference_audios.len()]
            .iter()
            .filter(|n| **n > 0)
            .count()
            > 1
    {
        return Err(invalid("该模型不允许混用多类参考素材"));
    }

    let seconds = match request.get("seconds").filter(|v| !v.is_null()) {
        Some(raw) => coerce_seconds(raw)
            .ok_or_else(|| invalid(&format!("seconds 要写成秒数（如 5 或 \"5\"），给定 {raw}")))?,
        None => generation["defaultSeconds"].as_i64().unwrap_or(DEFAULT_SECONDS),
    };
    if let (Some(low), Some(high)) = (
        generation["minSeconds"].as_i64(),
        generation["maxSeconds"].as_i64(),
    ) {
        if !(low..=high).contains(&seconds) {
            return Err(invalid(&format!(
                "时长必须在 {low} 到 {high} 秒之间（给定 {seconds}）"
            )));
        }
    }

    let declared_resolutions: Vec<Value> = generation["resolutions"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let default_resolution = generation["defaultResolution"].as_str().unwrap_or("");
    let asked_resolution = request["resolution"].as_str().map(str::trim).filter(|s| !s.is_empty());
    let asked_size = request["size"].as_str().map(str::trim).filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("auto"));
    let mut resolution = default_resolution.to_string();
    if let Some(asked) = asked_resolution {
        if !declared_resolutions.is_empty() {
            let hit = declared_resolutions.iter().find_map(|item| {
                item.as_str().filter(|name| name.eq_ignore_ascii_case(asked)).map(str::to_string)
            });
            if let Some(hit) = hit {
                resolution = hit;
            } else if !default_resolution.is_empty() {
                resolution = default_resolution.to_string();
            } else {
                resolution = asked.to_string();
            }
        } else {
            resolution = asked.to_string();
        }
    } else if let Some(size) = asked_size {
        if let Some(hit) = size_to_resolution(size, &declared_resolutions) {
            resolution = hit;
        }
    }

    let mut aspect_ratio = None;
    if !has_image {
        let allowed: Vec<String> = generation["aspectRatios"]
            .as_array()
            .map(|list| {
                list.iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect()
            })
            .filter(|list: &Vec<String>| !list.is_empty())
            .unwrap_or_else(|| ASPECT_RATIOS.iter().map(|s| s.to_string()).collect());
        let default_ratio = generation["defaultAspectRatio"]
            .as_str()
            .filter(|s| !s.is_empty())
            .unwrap_or(DEFAULT_ASPECT_RATIO)
            .to_string();
        let asked = request["aspect_ratio"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| asked_size.map(|size| aspect_ratio_from_size(size).to_string()))
            .unwrap_or_else(|| default_ratio.clone());
        aspect_ratio = Some(
            allowed
                .iter()
                .find(|item| item.eq_ignore_ascii_case(&asked))
                .cloned()
                .unwrap_or(default_ratio),
        );
    }

    let mut enable_audio = request["enable_audio"]
        .as_bool()
        .or_else(|| generation["defaultEnableAudio"].as_bool())
        .unwrap_or(true);
    if generation["audioMode"].as_str() == Some("always-on") && !enable_audio {
        enable_audio = true;
    }

    let mut body = json!({
        "prompt": prompt,
        "model": model,
        "seconds": seconds,
        "negative_prompt": negative,
        "watermark": false,
    });
    if let Some(url) = image_url {
        body["image_url"] = json!(url);
    }
    if let Some(url) = last_image_url {
        body["last_image_url"] = json!(url);
    }
    if !reference_images.is_empty() {
        body["reference_images"] = json!(reference_images);
    }
    if !reference_videos.is_empty() {
        body["reference_videos"] = json!(reference_videos);
    }
    if !reference_audios.is_empty() {
        body["reference_audios"] = json!(reference_audios);
    }
    let mut extra = json!({ "enable_audio": enable_audio });
    if !resolution.is_empty() {
        extra["resolution"] = json!(resolution);
    }
    if let Some(ratio) = aspect_ratio {
        extra["aspect_ratio"] = json!(ratio);
    }
    body["extra_parameters"] = extra;
    Ok(json!({
        "body": body,
        "seconds": seconds.to_string(),
        "resolution": resolution,
    }))
}

pub fn generate(params: &Value) -> Result<Value> {
    let original = &params["body"];
    let model = original["model"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| invalid("视频请求缺少model"))?;
    let current = session::ensure(false)?;
    let declared = catalog::check(&current, model)?;
    if declared
        .as_ref()
        .is_some_and(|row| row["kind"].as_str().is_some_and(|kind| kind != "video"))
    {
        return Err(invalid("该WorkBuddy模型不是视频模型，请选择已声明的视频模型"));
    }
    let generation = declared
        .as_ref()
        .and_then(|row| row.get("videoGeneration"))
        .filter(|v| v.is_object())
        .cloned()
        .unwrap_or(json!({}));
    let built = validate_and_build(model, original, &generation)?;
    let body = built["body"].clone();
    let response = network::open(
        "POST",
        &current.endpoint()?,
        "/v2/videos/generations",
        headers::media(&current.secret)?,
        Some(&body),
    )
    .map_err(|_| uncertain("WorkBuddy视频提交结果未确认，未自动重试"))?;
    let reply = network::read(response, 1024 * 1024).map_err(|_| uncertain("WorkBuddy视频提交响应无法确认，未自动重试"))?;
    if !reply.ok() {
        return Err(errors::upstream(reply.status, &reply.value, &current.secrets()));
    }
    let data = reply.value.get("data").cloned().unwrap_or(json!({}));
    let task_id = data["id"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| Error::http(502, "上游没返回 task id，无法进入轮询").with_code("video_output_uncertain"))?;
    let mut out = json!({
        "id": task_id,
        "object": "video",
        "status": "queued",
        "model": model,
        "created_at": sdk::now() / 1000,
        "seconds": built["seconds"],
    });
    if !built["resolution"].as_str().unwrap_or("").is_empty() {
        out["resolution"] = built["resolution"].clone();
    }
    Ok(out)
}

fn status_out(status: &str) -> &'static str {
    match status {
        "queued" | "waiting" | "submitting" => "queued",
        "running" => "in_progress",
        "completed" => "completed",
        "rejected" | "failed" | "lost" | "cancelled" => "failed",
        _ => "in_progress",
    }
}

fn error_code_for(status: &str) -> Option<&'static str> {
    match status {
        "rejected" => Some("invalid_request"),
        "lost" => Some("task_lost"),
        "cancelled" => Some("cancelled"),
        "failed" => Some("upstream_error"),
        _ => None,
    }
}

fn task_error(data: &Value) -> Option<(String, Option<String>)> {
    let raw = data.get("error")?;
    if raw.is_null() {
        return None;
    }
    if let Some(text) = raw.as_str().filter(|s| !s.trim().is_empty()) {
        return Some((text.trim().to_string(), None));
    }
    let obj = raw.as_object()?;
    let message = ["message", "msg", "error_message", "detail"]
        .iter()
        .find_map(|key| obj.get(*key).and_then(Value::as_str).filter(|s| !s.trim().is_empty()))
        .map(str::to_string);
    let code = ["code", "error_code", "type"].iter().find_map(|key| {
        obj.get(*key).and_then(|v| {
            v.as_str()
                .map(str::to_string)
                .or_else(|| v.as_i64().map(|n| n.to_string()))
        })
    });
    let message = message.unwrap_or_else(|| {
        if let Some(ref code) = code {
            format!("上游错误码 {code}（未给说明）")
        } else {
            raw.to_string().chars().take(400).collect()
        }
    });
    Some((message, code))
}

pub fn retrieve(params: &Value) -> Result<Value> {
    let task_id = params["video_id"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| invalid("缺少 video_id"))?;
    let current = session::ensure(false)?;
    let body = json!({ "task_id": task_id });
    let response = network::open(
        "POST",
        &current.endpoint()?,
        "/v2/videos/tasks",
        headers::media(&current.secret)?,
        Some(&body),
    )
    .map_err(|_| Error::http(502, "WorkBuddy视频状态查询失败").with_code("video_retrieve_failed"))?;
    let reply = network::read(response, 4 * 1024 * 1024)
        .map_err(|_| Error::http(502, "WorkBuddy视频状态响应无法解析").with_code("video_retrieve_failed"))?;
    if !reply.ok() {
        return Err(errors::upstream(reply.status, &reply.value, &current.secrets()));
    }
    let data = reply.value.get("data").cloned().unwrap_or(json!({}));
    let status = data["status"]
        .as_str()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "unknown".into());
    let mut out = json!({
        "id": task_id,
        "object": "video",
        "status": status_out(&status),
    });
    let mut videos = Vec::new();
    if status == "completed" {
        if let Some(rows) = data["data"].as_array() {
            for row in rows {
                if let Some(url) = row["url"].as_str().filter(|s| !s.is_empty()) {
                    videos.push(json!(url));
                }
            }
        }
        if let Some(first) = videos.first() {
            out["url"] = first.clone();
        }
        if !videos.is_empty() {
            out["videos"] = json!(videos);
        }
    }
    if let Some(credit) = data["usage"]["credit"].as_f64() {
        out["credit"] = json!(credit);
    }
    if let Some(code) = error_code_for(&status) {
        let (message, upstream_code) = task_error(&data).unwrap_or_else(|| ("上游未给出失败原因".into(), None));
        let mut error = json!({ "code": code, "message": message });
        if let Some(upstream_code) = upstream_code {
            error["upstream_code"] = json!(upstream_code);
        }
        out["error"] = error;
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_text_to_video_request_like_upstream() {
        let generation = json!({
            "resolutions": ["768P", "2K"],
            "defaultResolution": "768P",
            "defaultAspectRatio": "16:9",
            "audioMode": "always-on",
            "defaultSeconds": 5,
            "minSeconds": 4,
            "maxSeconds": 15,
            "maxPromptLength": 2000
        });
        let request = json!({
            "model": "minimax-video-h3",
            "prompt": "一只猫在草地上奔跑",
            "seconds": "6",
            "size": "1280x720",
            "enable_audio": false
        });
        let built = validate_and_build("minimax-video-h3", &request, &generation).unwrap();
        let body = &built["body"];
        assert_eq!(body["model"], "minimax-video-h3");
        assert_eq!(body["seconds"], 6);
        assert_eq!(body["watermark"], false);
        assert_eq!(body["negative_prompt"], "");
        assert_eq!(body["extra_parameters"]["resolution"], "768P");
        assert_eq!(body["extra_parameters"]["aspect_ratio"], "16:9");
        assert_eq!(body["extra_parameters"]["enable_audio"], true);
        assert_eq!(built["seconds"], "6");
    }

    #[test]
    fn image_to_video_omits_aspect_ratio_and_accepts_data_url() {
        let request = json!({
            "model": "kling-video-v3",
            "prompt": "镜头推进",
            "image": "data:image/png;base64,iVBORw0KGgo="
        });
        let built = validate_and_build("kling-video-v3", &request, &json!({})).unwrap();
        let body = &built["body"];
        assert_eq!(body["image_url"], "data:image/png;base64,iVBORw0KGgo=");
        assert!(body["extra_parameters"].get("aspect_ratio").is_none());
    }

    #[test]
    fn rejects_bad_seconds_and_local_image_path() {
        let generation = json!({"minSeconds": 4, "maxSeconds": 15});
        let bad_seconds = json!({"prompt": "x", "seconds": 1});
        assert!(validate_and_build("kling-video-v3", &bad_seconds, &generation).is_err());
        let local = json!({"prompt": "x", "image": "C:\\\\Users\\\\me\\\\a.png"});
        let error = validate_and_build("kling-video-v3", &local, &json!({})).unwrap_err();
        assert!(error.message.contains("data:image"));
    }

    #[test]
    fn maps_upstream_status_and_error_codes() {
        assert_eq!(status_out("running"), "in_progress");
        assert_eq!(status_out("completed"), "completed");
        assert_eq!(status_out("rejected"), "failed");
        assert_eq!(error_code_for("rejected"), Some("invalid_request"));
        assert_eq!(error_code_for("lost"), Some("task_lost"));
        assert_eq!(error_code_for("cancelled"), Some("cancelled"));
        assert_eq!(error_code_for("failed"), Some("upstream_error"));
        let (message, code) = task_error(&json!({"error": {"code": "2013", "message": "bad url"}})).unwrap();
        assert_eq!(message, "bad url");
        assert_eq!(code.as_deref(), Some("2013"));
    }
}
