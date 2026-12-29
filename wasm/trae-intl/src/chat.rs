//! TRAE 国际版流式对话转发（按账号 SG / US 区域自动选择模型主机，会话与国内版隔离）。

use super::{
    account, client, credentials, endpoints, errors, events::Decoder, headers, models, payload,
    refresh, stream::Output, util,
};
use agent2api_wasm_sdk::{self as sdk, http, Error, Result, Value};
use sha2::Digest;

struct HashWriter<'a>(&'a mut sha2::Sha256);

impl std::io::Write for HashWriter<'_> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.update(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn session(params: &Value, record: &Value) -> Result<String> {
    let raw = params["session"].as_str().unwrap_or("").trim();
    if raw.len() > 4096 {
        return Err(Error::http(400, "TRAE 国际版会话标识过长"));
    }
    let first = params["body"]["messages"]
        .as_array()
        .and_then(|messages| messages.iter().find(|message| message["role"] == "user"))
        .and_then(|message| message.get("content"));
    let caller = params["traeCaller"]
        .as_str()
        .filter(|value| value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .unwrap_or("host-local");
    let secret = credentials::parse(&record["secret"])?;
    let identity = if util::scalar(&secret["uid"]).is_empty() {
        util::digest(util::text(&secret, &["accessToken"]).as_bytes())
    } else {
        account::identity(&secret)
    };
    let mut hasher = sha2::Sha256::new();
    hasher.update(b"trae-intl:");
    hasher.update(record["id"].as_str().unwrap_or("").as_bytes());
    hasher.update(b":");
    hasher.update(caller.as_bytes());
    hasher.update(b":");
    hasher.update(identity.as_bytes());
    hasher.update(b":");
    if !raw.is_empty() {
        hasher.update(b"session:");
        hasher.update(raw.as_bytes());
    } else if let Some(first) = first {
        hasher.update(b"message:");
        let _ = serde_json::to_writer(HashWriter(&mut hasher), first);
    } else {
        let fallback = util::uuid()?;
        hasher.update(fallback.as_bytes());
    }
    let mut bytes = hasher.finalize().to_vec();
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let digest = util::hex(&bytes[..16]);
    Ok(format!(
        "{}-{}-{}-{}-{}",
        &digest[..8],
        &digest[8..12],
        &digest[12..16],
        &digest[16..20],
        &digest[20..32]
    ))
}

fn consume(mut response: http::Response, output: &mut Output) -> Result<()> {
    let mut decoder = Decoder::default();
    loop {
        let bytes = match response.read() {
            Ok(Some(bytes)) => bytes,
            Ok(None) => {
                for event in decoder.finish()? {
                    output.apply(event)?;
                }
                break;
            }
            Err(error) => {
                output.fail(errors::transport(error))?;
                break;
            }
        };
        for event in decoder.push(&bytes)? {
            output.apply(event)?;
            if !output.started && output.failure.is_some() {
                return output.end();
            }
            if output.terminal {
                return output.end();
            }
        }
    }
    output.end()
}

pub fn forward(mut params: Value) -> Result<()> {
    let model = params["model"].as_str().unwrap_or("").trim().to_string();
    if model.is_empty() || model.len() > 256 {
        return Err(Error::http(400, "TRAE 国际版模型名称无效"));
    }
    let shown = params["responseModel"]
        .as_str()
        .filter(|v| !v.is_empty())
        .unwrap_or(&model)
        .to_string();
    let mut record = refresh::ensure(false, None)?;
    let mut renewed = false;
    let routes = match models::for_chat(&record, &model) {
        Ok(routes) => routes,
        Err(error) if error.code.as_deref() == Some("trae_session_expired") => {
            record = refresh::ensure(true, Some(&record["secret"]))?;
            renewed = true;
            models::for_chat(&record, &model)?
        }
        Err(error) => return Err(error),
    };
    let session = session(&params, &record)?;
    let raw_body = sdk::take_body(&mut params).unwrap_or(Value::Null);
    drop(params);
    if routes.is_empty() {
        return Err(Error::http(404, "TRAE 国际版没有可用的模型通道"));
    }
    let mut prepared = payload::Prepared::new(raw_body, &session)?;
    let declared_tools = prepared.declared_tool_names();
    let mut last = Error::http(404, "TRAE 国际版没有可用的模型通道");
    for route in routes {
        let body = match prepared.for_route(&route) {
            Ok(body) => body,
            Err(error) if error.code.as_deref() == Some("trae_route_capability") => {
                last = error;
                continue;
            }
            Err(error) => return Err(error),
        };
        loop {
            let secret = credentials::parse(&record["secret"])?;
            account::unchanged(&record["secret"])?;
            let response = http::open(
                "POST",
                &format!("{}{}", endpoints::agent_host(&secret), endpoints::CHAT),
                headers::chat(&secret, true)?,
                Some(body),
            )
            .map_err(errors::transport)?;
            let status = response.status;
            let json_response = response.headers["content-type"]
                .as_str()
                .unwrap_or("")
                .contains("application/json");
            let mut output = Output::with_tools(&shown, declared_tools.clone())?;
            let result = if !(200..300).contains(&status) || json_response {
                match client::read(response) {
                    Ok(reply) => Err(errors::upstream(status, &reply.body)),
                    Err(error) => Err(error),
                }
            } else {
                let result = consume(response, &mut output);
                match result {
                    Err(error) => {
                        output.fail(error)?;
                        output.end()
                    }
                    other => other,
                }
            };
            if output.started || output.observed_tools() {
                if result.is_ok() {
                    let _ = models::remember(&record["secret"], &model, &route);
                }
                return result;
            }
            match result {
                Ok(()) => {
                    let _ = models::remember(&record["secret"], &model, &route);
                    return Ok(());
                }
                Err(error) if error.code.as_deref() == Some("trae_session_expired") && !renewed => {
                    record = refresh::ensure(true, Some(&record["secret"]))?;
                    renewed = true;
                    if !models::for_chat(&record, &model)?.contains(&route) {
                        return Err(Error::http(
                            409,
                            "TRAE 国际版续期后的模型通道已变化，请重新发送请求",
                        )
                        .with_code("local_precondition"));
                    }
                }
                Err(error) if errors::route_retry(&error, status) => {
                    last = error;
                    break;
                }
                Err(error) => return Err(error),
            }
        }
    }
    Err(last)
}
