//! WorkBuddy 国内区 `/miora/v1` 任务请求体、上传/轮询响应解析与错误映射。
//! release 为 `panic = "abort"`：本文件零 unwrap/expect/panic。

use super::super::errors;
use super::miora_spec::{non_empty, positive_u64, string_map, SizePlan, IMAGE_CAPABILITY};
use super::super::util;
use agent2api_wasm_sdk::{json, Error, Result, Value};
use serde_json::Map;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UploadSpec {
    pub file_key: String,
    pub reused: bool,
    pub upload_url: Option<String>,
    pub method: String,
    pub headers: Vec<(String, String)>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct TaskState {
    pub task_id: String,
    pub status: String,
    pub image_urls: Vec<String>,
    pub artifact_expired: bool,
    pub credit: Option<f64>,
    pub next_poll_after_ms: Option<u64>,
    pub error_code: Option<String>,
    pub error_message: Option<String>,
}

pub fn is_terminal_status(status: &str) -> bool {
    matches!(
        status.trim().to_ascii_lowercase().as_str(),
        "succeeded" | "failed" | "cancelled" | "canceled"
    )
}

pub fn build_task_body(
    model: &str,
    prompt: &str,
    size_plan: &SizePlan,
    references: &[String],
    footnote: Option<&str>,
) -> Value {
    let mut params = Map::new();
    params.insert("prompt".into(), json!(prompt));
    if !references.is_empty() {
        let refs: Vec<Value> = references
            .iter()
            .map(|file_key| json!({ "file_key": file_key }))
            .collect();
        params.insert("references".into(), Value::Array(refs));
    }
    match size_plan {
        SizePlan::Size(size) => {
            params.insert("size".into(), json!(size));
        }
        SizePlan::ResolutionAspect {
            resolution,
            aspect_ratio,
        } => {
            if let Some(res) = resolution.as_deref().filter(|s| !s.is_empty()) {
                params.insert("resolution".into(), json!(res));
            }
            params.insert("aspect_ratio".into(), json!(aspect_ratio));
        }
    }
    if let Some(note) = footnote.map(str::trim).filter(|s| !s.is_empty()) {
        params.insert("footnote".into(), json!(note));
    }
    json!({
        "capability": IMAGE_CAPABILITY,
        "model": model,
        "params": Value::Object(params),
    })
}

fn data_of(payload: &Value) -> &Value {
    payload
        .as_object()
        .and_then(|obj| obj.get("data"))
        .unwrap_or(payload)
}

fn validate_https_url(raw: &str) -> bool {
    if raw.is_empty()
        || raw.len() > 8192
        || raw.chars().any(|c| c.is_control() || c.is_whitespace())
        || raw.contains('\\')
    {
        return false;
    }
    let Ok(parsed) = url::Url::parse(raw) else {
        return false;
    };
    parsed.scheme() == "https"
        && parsed.host_str().is_some()
        && parsed.username().is_empty()
        && parsed.password().is_none()
        && parsed.fragment().is_none()
}

pub fn parse_upload(payload: &Value) -> Result<UploadSpec> {
    let data = data_of(payload);
    let file_key = non_empty(data.get("file_key"))
        .or_else(|| non_empty(data.get("fileKey")))
        .ok_or_else(|| Error::http(502, "WorkBuddy新版上传响应缺少 file_key"))?;
    let reused = data.get("reused").and_then(Value::as_bool) == Some(true);
    if reused {
        return Ok(UploadSpec {
            file_key,
            reused: true,
            upload_url: None,
            method: "PUT".into(),
            headers: Vec::new(),
        });
    }
    let Some(upload) = data.get("upload").and_then(Value::as_object) else {
        return Err(Error::http(502, "WorkBuddy新版上传响应缺少上传地址"));
    };
    let raw_url = non_empty(upload.get("url"))
        .ok_or_else(|| Error::http(502, "WorkBuddy新版上传响应缺少上传地址"))?;
    if !validate_https_url(&raw_url) {
        return Err(Error::http(502, "WorkBuddy新版上传地址不是有效的 HTTPS 地址"));
    }
    let method = non_empty(upload.get("method"))
        .unwrap_or_else(|| "PUT".into())
        .to_ascii_uppercase();
    if method != "PUT" && method != "POST" {
        return Err(Error::http(502, "WorkBuddy新版上传方法不受支持"));
    }
    let mut headers = Vec::new();
    if let Some(map) = string_map(upload.get("headers")) {
        for (k, v) in map {
            if let Some(text) = v.as_str() {
                headers.push((k, text.to_string()));
            }
        }
    }
    Ok(UploadSpec {
        file_key,
        reused: false,
        upload_url: Some(raw_url),
        method,
        headers,
    })
}

fn parse_task_record(raw: &Value) -> Result<TaskState> {
    let obj = raw
        .as_object()
        .ok_or_else(|| Error::http(502, "WorkBuddy新版图片任务响应格式无效"))?;
    let task_id = non_empty(obj.get("task_id"))
        .or_else(|| non_empty(obj.get("taskId")))
        .or_else(|| non_empty(obj.get("id")))
        .ok_or_else(|| Error::http(502, "WorkBuddy新版图片任务响应缺少 task_id"))?;
    let status = non_empty(obj.get("status"))
        .unwrap_or_else(|| "unknown".into())
        .to_ascii_lowercase();
    let mut image_urls = Vec::new();
    let mut artifact_expired = false;
    if let Some(artifacts) = obj.get("artifacts").and_then(Value::as_array) {
        for artifact in artifacts {
            let Some(item) = artifact.as_object() else {
                continue;
            };
            let kind = non_empty(item.get("kind"))
                .map(|s| s.to_ascii_lowercase())
                .unwrap_or_default();
            let mime = non_empty(item.get("mime_type"))
                .or_else(|| non_empty(item.get("mimeType")))
                .map(|s| s.to_ascii_lowercase())
                .unwrap_or_default();
            if kind != "image" && !mime.starts_with("image/") {
                continue;
            }
            let url = non_empty(item.get("url"));
            if item.get("expired").and_then(Value::as_bool) == Some(true) || url.is_none() {
                artifact_expired = true;
                continue;
            }
            if let Some(url) = url.filter(|u| validate_https_url(u)) {
                image_urls.push(url);
            }
        }
    }
    let billing = obj.get("billing").and_then(Value::as_object);
    let credit = billing
        .and_then(|b| {
            b.get("actual_credit")
                .or_else(|| b.get("actualCredit"))
                .or_else(|| b.get("credit"))
        })
        .and_then(util::number)
        .filter(|n| *n >= 0.0);
    let next_poll_after_ms = positive_u64(
        obj.get("next_poll_after_ms")
            .or_else(|| obj.get("nextPollAfterMs")),
    )
    .filter(|ms| *ms > 0);
    let err = obj.get("error").and_then(Value::as_object);
    let error_code = err
        .and_then(|e| non_empty(e.get("code")).or_else(|| non_empty(e.get("error_code"))));
    let error_message = err
        .and_then(|e| non_empty(e.get("message")).or_else(|| non_empty(e.get("msg"))));
    Ok(TaskState {
        task_id,
        status,
        image_urls,
        artifact_expired,
        credit,
        next_poll_after_ms,
        error_code,
        error_message,
    })
}

pub fn parse_submitted_task(payload: &Value) -> Result<TaskState> {
    let data = data_of(payload);
    let target = data
        .as_object()
        .and_then(|obj| obj.get("task").filter(|v| v.is_object()))
        .unwrap_or(data);
    parse_task_record(target)
}

pub fn parse_task_list(payload: &Value) -> Result<Vec<TaskState>> {
    let data = data_of(payload);
    let items = if let Some(arr) = data.as_array() {
        arr
    } else if let Some(arr) = data.get("tasks").and_then(Value::as_array) {
        arr
    } else {
        return Ok(Vec::new());
    };
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        out.push(parse_task_record(item)?);
    }
    Ok(out)
}

pub fn is_route_missing(status: u16, body: &Value) -> bool {
    if status == 404 || status == 405 {
        return true;
    }
    let error_code = non_empty(body.get("error_code"))
        .or_else(|| non_empty(body.get("errorCode")))
        .unwrap_or_default();
    if error_code.eq_ignore_ascii_case("ROUTE_NOT_FOUND") {
        return true;
    }
    if errors::code(body) == Some(14401) {
        return true;
    }
    let msg = errors::message(body).to_ascii_lowercase();
    msg.contains("route config not found") || msg.contains("14401")
}

pub fn map_http_error(status: u16, body: &Value, secrets: &[&str]) -> Error {
    if is_route_missing(status, body) {
        let detail = errors::clean(&format!("上游返回 {status}：{}", errors::message(body)), secrets);
        let mut err = Error::http(if status == 405 { 405 } else { 404 }, detail)
            .with_code("miora_route_missing");
        err.upstream_code = errors::code(body);
        return err;
    }
    let error_code = non_empty(body.get("error_code"))
        .or_else(|| non_empty(body.get("errorCode")))
        .unwrap_or_default()
        .to_ascii_uppercase();
    let msg = errors::message(body);
    let haystack = format!("{error_code} {msg}").to_ascii_lowercase();
    let clean_msg = |prefix: &str| {
        errors::clean(
            &if error_code.is_empty() {
                format!("{prefix}（HTTP {status}）：{msg}")
            } else {
                format!("{prefix}（HTTP {status}, {error_code}）：{msg}")
            },
            secrets,
        )
    };
    if error_code == "QUOTA_EXCEEDED"
        || errors::code(body) == Some(14018)
        || haystack.contains("quota exceeded")
        || haystack.contains("insufficient credit")
        || haystack.contains("credits exhausted")
        || msg.contains("额度用尽")
        || msg.contains("积分不足")
        || msg.contains("余额不足")
    {
        let mut err = Error::http(if status == 429 { 429 } else { 402 }, clean_msg("WorkBuddy额度不足"))
            .with_code("workbuddy_upstream");
        err.upstream_code = errors::code(body);
        return err;
    }
    if matches!(
        error_code.as_str(),
        "RATE_LIMITED" | "CONCURRENCY_LIMITED" | "UPSTREAM_BUSY"
    ) || status == 429
    {
        let mut err = Error::http(429, clean_msg("WorkBuddy生图限流或繁忙"))
            .with_code("workbuddy_upstream");
        err.upstream_code = errors::code(body);
        return err;
    }
    if matches!(
        error_code.as_str(),
        "UNAUTHENTICATED" | "UNAUTHORIZED" | "AUTH"
    ) || matches!(status, 401 | 403)
    {
        let mut err = Error::http(
            if status == 403 { 403 } else { 401 },
            clean_msg("WorkBuddy认证失效或无权限"),
        )
        .with_code("workbuddy_upstream");
        err.upstream_code = errors::code(body);
        return err;
    }
    if error_code == "CONTENT_REJECTED" {
        return Error::http(
            if (400..600).contains(&status) { status } else { 400 },
            clean_msg("WorkBuddy生图请求被内容审核拒绝"),
        )
        .with_code("workbuddy_content_blocked");
    }
    if error_code == "MODEL_NOT_AVAILABLE" {
        return Error::http(
            if (400..600).contains(&status) { status } else { 404 },
            clean_msg("WorkBuddy当前不可用此图片模型"),
        )
        .with_code("workbuddy_upstream");
    }
    if error_code == "INVALID_ARGUMENT" {
        return Error::http(400, clean_msg("WorkBuddy拒绝了图片请求参数"))
            .with_code("workbuddy_upstream");
    }
    errors::upstream(status, body, secrets)
}

pub fn map_task_failure(state: &TaskState, secrets: &[&str]) -> Error {
    let code = state.error_code.as_deref().unwrap_or("");
    let upper = code.to_ascii_uppercase();
    let msg = state
        .error_message
        .as_deref()
        .filter(|s| !s.is_empty())
        .unwrap_or("上游未说明失败原因");
    let suffix = if code.is_empty() {
        format!("task {}", state.task_id)
    } else {
        format!("task {}, {}", state.task_id, code)
    };
    let clean = |prefix: &str| errors::clean(&format!("{prefix}（{suffix}）：{msg}"), secrets);
    if matches!(state.status.as_str(), "cancelled" | "canceled") {
        return Error::http(502, clean("WorkBuddy生图任务已取消"))
            .with_code("image_task_cancelled");
    }
    let haystack = format!("{code} {msg}").to_ascii_lowercase();
    if upper == "QUOTA_EXCEEDED"
        || haystack.contains("quota exceeded")
        || haystack.contains("insufficient credit")
        || haystack.contains("credits exhausted")
    {
        return Error::http(402, clean("WorkBuddy额度不足")).with_code("workbuddy_upstream");
    }
    if matches!(
        upper.as_str(),
        "RATE_LIMITED" | "CONCURRENCY_LIMITED" | "UPSTREAM_BUSY"
    ) {
        return Error::http(429, clean("WorkBuddy生图限流或繁忙")).with_code("workbuddy_upstream");
    }
    if upper == "CONTENT_REJECTED" {
        return Error::http(400, clean("WorkBuddy生图请求被内容审核拒绝"))
            .with_code("workbuddy_content_blocked");
    }
    if upper == "INVALID_ARGUMENT" {
        return Error::http(400, clean("WorkBuddy拒绝了图片请求参数"))
            .with_code("workbuddy_upstream");
    }
    Error::http(502, clean("WorkBuddy生图任务失败")).with_code("workbuddy_upstream")
}
