//! WorkBuddy 国内区 `/miora/v1` 生图与改图执行链：
//! capabilities -> (uploads -> PUT) -> tasks (Idempotency-Key) -> batch-get -> 资源下载。
//! release 为 `panic = "abort"`：本文件零 unwrap/expect/panic。

use super::super::{endpoints, headers, network, session::Session, util};
use super::{download_failed, miora_spec, request_body, uncertain};
use agent2api_wasm_sdk::{self as sdk, http, images::Resource, json, Error, Result, Value};
use sha2::{Digest, Sha256};

const CAPABILITIES_TIMEOUT_MS: u64 = 15_000;
const UPLOAD_META_TIMEOUT_MS: u64 = 30_000;
const UPLOAD_PUT_TIMEOUT_MS: u64 = 60_000;
const SUBMIT_TIMEOUT_MS: u64 = 30_000;
const POLL_TIMEOUT_MS: u64 = 20_000;
const CANCEL_TIMEOUT_MS: u64 = 5_000;
const TOTAL_TIMEOUT_MS: i64 = 180_000;
const MAX_POLLS: usize = 360;
const MAX_JSON_BYTES: usize = 4 * 1024 * 1024;
const MAX_INLINE_BYTES: usize = 14 * 1024 * 1024;

fn request_json(
    method: &str,
    origin: &str,
    path: &str,
    headers: Value,
    body: Option<&Value>,
    timeout_ms: u64,
) -> Result<network::Reply> {
    let mut headers = headers;
    if body.is_some() {
        if let Some(fields) = headers.as_object_mut() {
            fields.retain(|name, _| !name.eq_ignore_ascii_case("content-type"));
            fields.insert("Content-Type".into(), Value::String("application/json".into()));
        }
    }
    let response = http::open_timeout(method, &endpoints::url(origin, path)?, headers, body, timeout_ms)
        .map_err(|mut err| {
            if err.message.trim().is_empty() {
                err.message = "WorkBuddy网络请求未完成".into();
            }
            err
        })?;
    network::read(response, MAX_JSON_BYTES)
}

pub fn fetch_capabilities(current: &Session) -> Result<Vec<Value>> {
    let origin = current.endpoint()?;
    let reply = request_json(
        "GET",
        &origin,
        miora_spec::CAPABILITIES_PATH,
        headers::framework(&current.secret)?,
        None,
        CAPABILITIES_TIMEOUT_MS,
    )?;
    let reply = if !reply.ok() && miora_spec::is_route_missing(reply.status, &reply.value) {
        if let Some(fallback) = endpoints::miora_fallback_origin(&origin) {
            request_json(
                "GET",
                fallback,
                miora_spec::CAPABILITIES_PATH,
                headers::framework(&current.secret)?,
                None,
                CAPABILITIES_TIMEOUT_MS,
            )?
        } else {
            reply
        }
    } else {
        reply
    };
    if !reply.ok() {
        return Err(miora_spec::map_http_error(
            reply.status,
            &reply.value,
            &current.secrets(),
        ));
    }
    Ok(miora_spec::parse_capabilities(&reply.value))
}

fn read_watermark_policy() -> String {
    sdk::settings::get(miora_spec::SETTING_WATERMARK_KEY)
        .ok()
        .and_then(|value| value.as_str().map(str::trim).map(str::to_string))
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| miora_spec::WATERMARK_OFF.into())
}

fn host_only(raw_url: &str) -> String {
    url::Url::parse(raw_url)
        .ok()
        .and_then(|url| url.host_str().map(str::to_string))
        .unwrap_or_else(|| "未知域名".into())
}

fn is_origin_rejected(err: &Error) -> bool {
    err.code.as_deref() == Some("forbidden")
        || err.message.contains("来源")
        || err.message.contains("白名单")
        || err.message.contains("未授权")
}

fn upload_reference(
    current: &Session,
    active_origin: &mut String,
    origin_locked: &mut bool,
    data_url: &str,
) -> Result<String> {
    let (mime, bytes) = request_body::decode_image(data_url)?;
    let sha256 = util::hex(&Sha256::digest(&bytes));
    let meta_body = json!({
        "mime_type": mime,
        "bytes": bytes.len(),
        "sha256": sha256,
    });
    let reply = request_json(
        "POST",
        active_origin,
        miora_spec::UPLOADS_PATH,
        headers::framework(&current.secret)?,
        Some(&meta_body),
        UPLOAD_META_TIMEOUT_MS,
    )?;
    let reply = if !*origin_locked
        && !reply.ok()
        && miora_spec::is_route_missing(reply.status, &reply.value)
    {
        if let Some(fallback) = endpoints::miora_fallback_origin(active_origin) {
            let next = request_json(
                "POST",
                fallback,
                miora_spec::UPLOADS_PATH,
                headers::framework(&current.secret)?,
                Some(&meta_body),
                UPLOAD_META_TIMEOUT_MS,
            )?;
            if next.ok() {
                *active_origin = fallback.to_string();
                *origin_locked = true;
            }
            next
        } else {
            reply
        }
    } else {
        reply
    };
    if !reply.ok() {
        return Err(miora_spec::map_http_error(
            reply.status,
            &reply.value,
            &current.secrets(),
        ));
    }
    *origin_locked = true;
    let spec = miora_spec::parse_upload(&reply.value)?;
    if spec.reused {
        return Ok(spec.file_key);
    }
    let Some(upload_url) = spec.upload_url.as_deref() else {
        return Err(Error::http(502, "WorkBuddy新版上传响应缺少上传地址"));
    };
    // 预签名直传绝不携带 WorkBuddy 账号认证头；仅透传上游返回的 upload.headers。
    let mut upload_headers = json!({});
    let mut has_content_type = false;
    if let Some(map) = upload_headers.as_object_mut() {
        for (name, value) in &spec.headers {
            if name.eq_ignore_ascii_case("content-type") {
                has_content_type = true;
            }
            map.insert(name.clone(), Value::String(value.clone()));
        }
        if !has_content_type {
            map.insert("Content-Type".into(), Value::String(mime.into()));
        }
    }
    let response = http::open_raw_timeout(
        &spec.method,
        upload_url,
        upload_headers,
        Some(&bytes),
        UPLOAD_PUT_TIMEOUT_MS,
    )
    .map_err(|err| {
        if is_origin_rejected(&err) {
            let host = host_only(upload_url);
            Error::http(
                502,
                format!(
                    "WorkBuddy新版参考图直传域名（{host}）不在插件允许名单中；请反馈补充该域名，或暂用文生图/旧版改图模型"
                ),
            )
            .with_code("miora_upload_origin_blocked")
        } else {
            Error::http(502, "WorkBuddy新版参考图上传未完成，未提交生图任务")
        }
    })?;
    let status = response.status;
    drop(response);
    if !(200..300).contains(&status) {
        return Err(Error::http(
            502,
            format!("WorkBuddy新版参考图直传失败（HTTP {status}），未提交生图任务"),
        ));
    }
    Ok(spec.file_key)
}

fn cancel_task(origin: &str, secret: &Value, task_id: &str) {
    let Ok(hdrs) = headers::framework(secret) else {
        return;
    };
    let path = format!(
        "{}{}/cancel",
        miora_spec::TASKS_PREFIX,
        endpoints::encode(task_id)
    );
    let empty = json!({});
    let _ = request_json("POST", origin, &path, hdrs, Some(&empty), CANCEL_TIMEOUT_MS);
}

pub fn generate(
    current: &Session,
    original: &Value,
    model: &str,
    declared: Option<&Value>,
    editing: bool,
) -> Result<Value> {
    let fetched_caps = if declared
        .and_then(|row| row.get("mioraCapabilities"))
        .is_some_and(Value::is_object)
    {
        None
    } else {
        fetch_capabilities(current).ok().and_then(|rows| {
            rows.into_iter()
                .find(|row| {
                    row["id"]
                        .as_str()
                        .is_some_and(|id| id.eq_ignore_ascii_case(model))
                })
                .and_then(|row| row.get("mioraCapabilities").cloned())
        })
    };
    let caps = declared
        .and_then(|row| row.get("mioraCapabilities"))
        .filter(|value| value.is_object())
        .or(fetched_caps.as_ref());

    let prompt = original["prompt"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| Error::http(400, "图片请求缺少prompt"))?;
    if let Some(limit) = caps
        .and_then(|c| c.get("promptLengthLimit"))
        .and_then(Value::as_u64)
        .filter(|v| *v > 0)
    {
        if prompt.chars().count() as u64 > limit {
            return Err(Error::http(
                400,
                format!("提示词超过该模型长度上限（最多 {limit} 个字符）"),
            ));
        }
    }
    if ["style", "background", "moderation"]
        .iter()
        .any(|key| original.get(*key).is_some_and(|v| !v.is_null()))
    {
        return Err(Error::http(
            400,
            "此WorkBuddy图片模型不接收风格或背景参数，请写在提示词中",
        ));
    }
    if original.get("mask").is_some_and(|v| !v.is_null()) {
        return Err(Error::http(400, "WorkBuddy图片编辑未声明蒙版支持"));
    }
    if original
        .get("n")
        .is_some_and(|v| !v.is_null() && v.as_u64() != Some(1))
    {
        return Err(Error::http(
            400,
            "此WorkBuddy新版图片模型单次请求仅支持生成1张图片",
        ));
    }

    let mut active_origin = current.endpoint()?;
    let mut origin_locked = false;
    let mut references = Vec::new();
    if editing {
        let max_ref = caps
            .and_then(|c| c.get("maxReferenceImages"))
            .and_then(Value::as_u64)
            .map(|n| n.clamp(1, 16) as usize)
            .unwrap_or(16);
        let images = original["images"]
            .as_array()
            .filter(|items| !items.is_empty() && items.len() <= max_ref)
            .ok_or_else(|| Error::http(400, format!("参考图需为1至{max_ref}张")))?;
        let mut inline_total = 0usize;
        for image in images {
            let url = image["image_url"]
                .as_str()
                .ok_or_else(|| Error::http(400, "参考图缺少内联地址"))?;
            inline_total = inline_total
                .checked_add(url.len())
                .filter(|total| *total <= MAX_INLINE_BYTES)
                .ok_or_else(|| Error::http(413, "参考图内联数据总大小不得超过14MiB"))?;
        }
        for image in images {
            let url = image["image_url"]
                .as_str()
                .ok_or_else(|| Error::http(400, "参考图缺少内联地址"))?;
            references.push(upload_reference(
                current,
                &mut active_origin,
                &mut origin_locked,
                url,
            )?);
        }
    }

    let size_plan = miora_spec::plan_size(model, caps, original["size"].as_str());
    let policy = read_watermark_policy();
    let footnote = miora_spec::resolve_footnote(original, caps, &policy);
    let task_body = miora_spec::build_task_body(
        model,
        prompt,
        &size_plan,
        &references,
        footnote.as_deref(),
    );

    let now_start = sdk::now();
    let idempotency_key = format!(
        "image-{}",
        &util::hash(&format!("{}:{now_start}", util::uuid()?))[..40]
    );
    let mut submit_headers = headers::framework(&current.secret)?;
    submit_headers["Idempotency-Key"] = json!(idempotency_key);
    let reply = request_json(
        "POST",
        &active_origin,
        miora_spec::TASKS_PATH,
        submit_headers,
        Some(&task_body),
        SUBMIT_TIMEOUT_MS,
    )
    .map_err(|_| uncertain())?;
    let reply = if !origin_locked
        && !reply.ok()
        && miora_spec::is_route_missing(reply.status, &reply.value)
    {
        if let Some(fallback) = endpoints::miora_fallback_origin(&active_origin) {
            let mut retry_headers = headers::framework(&current.secret)?;
            retry_headers["Idempotency-Key"] = json!(idempotency_key);
            let next = request_json(
                "POST",
                fallback,
                miora_spec::TASKS_PATH,
                retry_headers,
                Some(&task_body),
                SUBMIT_TIMEOUT_MS,
            )
            .map_err(|_| uncertain())?;
            active_origin = fallback.to_string();
            next
        } else {
            reply
        }
    } else {
        reply
    };
    if !reply.ok() {
        return Err(miora_spec::map_http_error(
            reply.status,
            &reply.value,
            &current.secrets(),
        ));
    }

    let mut state = miora_spec::parse_submitted_task(&reply.value).map_err(|_| uncertain())?;
    let mut polls = 0usize;
    while !miora_spec::is_terminal_status(&state.status) {
        let elapsed = sdk::now().saturating_sub(now_start);
        if elapsed >= TOTAL_TIMEOUT_MS || polls >= MAX_POLLS {
            cancel_task(&active_origin, &current.secret, &state.task_id);
            return Err(Error::http(
                504,
                format!(
                    "WorkBuddy生图任务等待超时（task {}），已尝试取消，未自动重新提交以免重复扣费",
                    state.task_id
                ),
            )
            .with_code("image_output_uncertain"));
        }
        let delay_ms = state.next_poll_after_ms.unwrap_or(2_000).clamp(500, 10_000);
        if sdk::sleep(delay_ms).is_err() {
            cancel_task(&active_origin, &current.secret, &state.task_id);
            return Err(uncertain());
        }
        polls += 1;
        let poll_body = json!({ "task_ids": [state.task_id] });
        let poll_reply = request_json(
            "POST",
            &active_origin,
            miora_spec::BATCH_GET_PATH,
            headers::framework(&current.secret)?,
            Some(&poll_body),
            POLL_TIMEOUT_MS,
        )
        .map_err(|_| uncertain())?;
        if !poll_reply.ok() {
            if miora_spec::is_route_missing(poll_reply.status, &poll_reply.value) {
                cancel_task(&active_origin, &current.secret, &state.task_id);
            }
            return Err(uncertain());
        }
        if let Ok(list) = miora_spec::parse_task_list(&poll_reply.value) {
            if let Some(next) = list.into_iter().find(|item| item.task_id == state.task_id) {
                state = next;
            }
        }
    }

    if state.status != "succeeded" {
        return Err(miora_spec::map_task_failure(&state, &current.secrets()));
    }
    if state.image_urls.is_empty() {
        return Err(Error::http(
            502,
            if state.artifact_expired {
                format!(
                    "WorkBuddy生图任务已完成但结果已过期（task {}），未自动重新提交以免重复扣费",
                    state.task_id
                )
            } else {
                format!(
                    "WorkBuddy生图任务已完成但未返回图片链接（task {}），未自动重新提交以免重复扣费",
                    state.task_id
                )
            },
        )
        .with_code("image_output_uncertain"));
    }

    let mut images = Vec::with_capacity(state.image_urls.len());
    for url in &state.image_urls {
        let image = Resource::fetch_public(url)
            .and_then(Resource::image_result)
            .map_err(download_failed)?;
        images.push(image);
    }
    let mut output = json!({ "created": sdk::now() / 1000, "data": images });
    if let Some(credit) = state.credit {
        output["usage"] = json!({ "credit": credit });
    }
    Ok(output)
}
