//! 通用声明式本机客户端只读凭据通道封装（`desktop.credentials.declarative.v1`）。

use crate::{host, json, Error, Result, Value};

pub fn read(source_id: Option<&str>) -> Result<Value> {
    let params = match source_id {
        Some(id) => json!({ "sourceId": id }),
        None => json!({}),
    };
    host("desktop.credentials.read", params)
}

pub fn read_content(source_id: Option<&str>, max_bytes: usize) -> Result<String> {
    let value = read(source_id)?;
    let content = value["content"]
        .as_str()
        .filter(|s| !s.is_empty() && s.len() <= max_bytes)
        .ok_or_else(|| Error::http(502, "宿主未返回有效的本机凭据文本"))?;
    for key in ["sourceId", "sourceRevision"] {
        if !value[key]
            .as_str()
            .is_some_and(|s| !s.is_empty() && s.len() <= 256 && !s.chars().any(char::is_control))
        {
            return Err(Error::http(502, "宿主本机凭据响应缺少来源信息"));
        }
    }
    Ok(content.to_string())
}
