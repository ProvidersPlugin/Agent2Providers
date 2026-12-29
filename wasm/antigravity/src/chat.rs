//! 通过官方 `agy acp` 通道完成流式对话、思考输出、图片输入与客户端 MCP 工具往返。
//! 对话体中的公网图片 URL 先经宿主受控 `resource.fetch_public` 转为内联 base64，不携带账号凭证。

use super::{account, catalog_shape, model_rules, models, refresh, settings};
use agent2api_wasm_sdk::{self as sdk, antigravity_acp, json, Error, Result, Value};
use base64::Engine;

const MAX_INLINE_IMAGE_BYTES: usize = 20 * 1024 * 1024;

pub fn forward(mut params: Value) -> Result<()> {
    let body = sdk::take_body(&mut params)
        .filter(Value::is_object)
        .ok_or_else(|| Error::http(400, "Antigravity 请求缺少有效对话体").with_code("local_precondition"))?;
    let requested = params["wire_model"]
        .as_str()
        .filter(|s| !s.is_empty())
        .or_else(|| body["model"].as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    if requested.is_empty() || requested.len() > 512 || requested.chars().any(char::is_control) {
        return Err(
            Error::http(400, "Antigravity 请求缺少有效模型名称").with_code("local_precondition"),
        );
    }
    if catalog_shape::image(&requested) {
        return Err(Error::http(
            400,
            "Antigravity 已切换为官方 ACP 通道，不再支持直连图片生成/编辑模型",
        )
        .with_code("local_precondition"));
    }
    if catalog_shape::is_orchestrator(&requested) {
        return Err(Error::http(
            400,
            format!(
                "Antigravity 官方 CLI 桥接模式不提供 Orchestrator 系列模型（{requested} 依赖内置文件和终端工具，桥接下无法生效）；请改用对应的基础模型 {}",
                catalog_shape::orchestrator_planner(&requested)
            ),
        )
        .with_code("invalid_prompt"));
    }

    let effort = model_rules::read_client_level(&body);
    let record = account::current()?;
    let list = models::for_account(&record).unwrap_or_else(|_| catalog_shape::fallback());
    let target = catalog_shape::resolve_target(&list, &requested, effort.as_deref());
    let effective_effort = effort
        .filter(|lvl| !model_rules::reasoning_is_off(lvl))
        .or(target.level);

    let prepared_body = inline_remote_images(body)?;
    let agy_path = settings::agy_path();
    let minimal_agent = settings::minimal_agent();
    let reply = antigravity_acp::chat(
        &target.wire_model,
        effective_effort.as_deref(),
        &prepared_body,
        agy_path.as_deref(),
        minimal_agent,
    )?;
    let _ = refresh::persist_patch(record, &reply["refreshedToken"]);
    Ok(())
}

fn inline_remote_images(mut body: Value) -> Result<Value> {
    let Some(messages) = body.get_mut("messages").and_then(Value::as_array_mut) else {
        return Ok(body);
    };
    for msg in messages {
        let Some(parts) = msg.get_mut("content").and_then(Value::as_array_mut) else {
            continue;
        };
        for part in parts {
            if part["type"].as_str() != Some("image_url") {
                continue;
            }
            let raw_url = part
                .pointer("/image_url/url")
                .and_then(Value::as_str)
                .or_else(|| part["image_url"].as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            if raw_url.is_empty() || raw_url.starts_with("data:") {
                continue;
            }
            if !raw_url.starts_with("https://") && !raw_url.starts_with("http://") {
                return Err(Error::http(400, "图片地址仅支持 base64 data URL 或公开 HTTP(S) 链接")
                    .with_code("local_precondition"));
            }
            let data_url = fetch_public_image_as_data_url(&raw_url)?;
            if part["image_url"].is_object() {
                part["image_url"]["url"] = json!(data_url);
            } else {
                part["image_url"] = json!({ "url": data_url });
            }
        }
    }
    Ok(body)
}

fn fetch_public_image_as_data_url(url: &str) -> Result<String> {
    let fetched = sdk::host("resource.fetch_public", json!({ "url": url }))?;
    let id = fetched["id"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| Error::http(400, "下载公开图片失败"))?;
    let mime = fetched["mime"]
        .as_str()
        .map(str::trim)
        .filter(|s| s.starts_with("image/"))
        .unwrap_or("image/png")
        .to_string();
    let mut raw = Vec::new();
    let mut offset = 0usize;
    loop {
        let chunk = sdk::host(
            "resource.read",
            json!({ "id": id, "offset": offset, "length": 64 * 1024 }),
        )?;
        let data = chunk["data"].as_str().unwrap_or("");
        if !data.is_empty() {
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(data)
                .map_err(|_| Error::http(502, "图片资源解码失败"))?;
            offset = offset.saturating_add(bytes.len());
            if offset > MAX_INLINE_IMAGE_BYTES {
                let _ = sdk::host("resource.remove", json!({ "id": id }));
                return Err(Error::http(413, "图片体积超过 20 MiB 上限"));
            }
            raw.extend_from_slice(&bytes);
        }
        if chunk["eof"] == true || data.is_empty() {
            break;
        }
    }
    let _ = sdk::host("resource.remove", json!({ "id": id }));
    let encoded = base64::engine::general_purpose::STANDARD.encode(&raw);
    Ok(format!("data:{mime};base64,{encoded}"))
}
