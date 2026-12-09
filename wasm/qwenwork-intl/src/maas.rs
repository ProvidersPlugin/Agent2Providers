//! 千问办公国际版 MaaS 动态会话通道与桌面模型目录（chat-modes）。
//!
//! 两步签发：携带宿主 OAuth 凭据与桌面身份头向 `gateway.qwenwork.ai/api/desktop-sessions`
//! 申请临时 MaaS Bearer 令牌与服务端分配的 `.qwenwork.ai` 单级子域 `base_url`，再经
//! `<base_url>/v1/{chat/completions,messages,responses}` 发起对话；凭据缓存于账号隔离状态，
//! 到期前 10 分钟内优先尝试 exchange 续签，失败或 401 时重新签发。
use super::{account, client, endpoints, errors, refresh, util};
use agent2api_wasm_sdk::{
    self as sdk, http, json, protocol, sse::SseDecoder, state, AccountLock, Error, Result, Value,
};
use std::collections::BTreeMap;

const SESSION_STATE_KEY: &str = "qwenwork-intl-maas-session";
const MAX_MAAS_BODY: usize = agent2api_wasm_sdk::MAX_MESSAGE;

#[derive(Clone)]
pub struct MaasSession {
    pub access_token: String,
    pub base_url: String,
    pub session_id: String,
    pub expires_at_ms: i64,
    pub ttl_ms: i64,
}

fn desktop_platform() -> Result<&'static str> {
    match sdk::host("runtime.platform", json!({}))?.as_str() {
        Some("win") => Ok("win32"),
        Some("mac") => Ok("darwin"),
        Some("linux") => Ok("linux"),
        _ => Ok("linux"),
    }
}

fn desktop_arch() -> Result<&'static str> {
    match sdk::host("runtime.architecture", json!({}))?.as_str() {
        Some("x86_64") => Ok("x64"),
        Some("aarch64") => Ok("arm64"),
        _ => Ok("x64"),
    }
}

pub fn desktop_headers(token: &str) -> Result<Value> {
    Ok(json!({
        "User-Agent": endpoints::MAAS_USER_AGENT,
        "Accept": "application/json",
        "Authorization": format!("Bearer {token}"),
        "X-Request-Id": util::uuid()?,
        "X-QwenWork-Version": endpoints::MAAS_CLIENT_VERSION,
        "X-QwenWork-Release-Version": endpoints::MAAS_CLIENT_RELEASE,
        "X-QwenWork-Build": endpoints::MAAS_CLIENT_BUILD,
        "X-QwenWork-Platform": desktop_platform()?,
        "X-QwenWork-Arch": desktop_arch()?,
        "X-QwenWork-Channel": "stable",
        "X-QwenWork-App-Mode": "standard",
    }))
}

fn valid_label(label: &str) -> bool {
    !label.is_empty()
        && label.len() <= 63
        && !label.starts_with('-')
        && !label.ends_with('-')
        && label
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
}

/// 严格校验服务端签发的 `base_url`：仅允许 `https://<single-label>.qwenwork.ai`（可选 `/v1`），
/// 归一为 `https://<host>`，拒绝端口、路径注入、跨域名或回退地址。
pub fn normalize_base_url(raw: &str) -> Result<String> {
    let trimmed = raw.trim().trim_end_matches('/');
    let rest = trimmed
        .strip_prefix("https://")
        .ok_or_else(|| Error::http(502, "千问办公 MaaS 签发的服务地址不是有效 HTTPS 来源"))?;
    if rest.contains(['@', '?', '#', '\\', ':'])
        || rest.chars().any(|ch| ch.is_control() || ch.is_whitespace())
    {
        return Err(Error::http(502, "千问办公 MaaS 签发的服务地址包含非法字符或端口"));
    }
    let (host, path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, ""),
    };
    if !matches!(path, "" | "/v1") {
        return Err(Error::http(502, "千问办公 MaaS 签发的服务路径不在允许范围内"));
    }
    let host_lower = host.to_ascii_lowercase();
    let Some(sub) = host_lower.strip_suffix(endpoints::MAAS_HOST_SUFFIX) else {
        return Err(Error::coded(
            "千问办公 MaaS 签发的服务域名不属于受控国际域",
            "forbidden",
        ));
    };
    if sub.contains('.') || !valid_label(sub) {
        return Err(Error::coded(
            "千问办公 MaaS 签发的服务域名不是合法单级子域",
            "forbidden",
        ));
    }
    Ok(format!("https://{host_lower}"))
}

fn response_is_html(content_type: &str, bytes: &[u8]) -> bool {
    if content_type.contains("text/html") || content_type.contains("application/xhtml") {
        return true;
    }
    let prefix = std::str::from_utf8(&bytes[..bytes.len().min(256)])
        .unwrap_or("")
        .trim_start()
        .to_ascii_lowercase();
    prefix.starts_with("<!doctype html") || prefix.starts_with("<html")
}

pub fn fetch_chat_modes(snapshot: &account::Snapshot) -> Result<Value> {
    account::unchanged(snapshot)?;
    let url = client::url(endpoints::CHAT_MODES)?;
    let headers = desktop_headers(&snapshot.credentials.access)?;
    let response = http::open_timeout("GET", &url, headers, None, 20_000)
        .map_err(|error| client::transport(error, "桌面模型目录查询"))?;
    let status = response.status;
    let content_type = response.headers["content-type"]
        .as_str()
        .unwrap_or("")
        .to_ascii_lowercase();
    let bytes = response
        .bytes(4 * 1024 * 1024)
        .map_err(|error| client::transport(error, "桌面模型目录查询"))?;
    account::unchanged(snapshot)?;
    if response_is_html(&content_type, &bytes) {
        return Err(Error::http(
            502,
            "千问办公桌面模型目录返回了校验页面而非 JSON，请检查客户端标识或网络环境",
        ));
    }
    let value: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    if !(200..300).contains(&status) {
        return Err(errors::failure(status, &value));
    }
    if !value.is_object() {
        return Err(Error::http(502, "千问办公桌面模型目录未返回有效 JSON 对象"));
    }
    if errors::has_error(&value) {
        return Err(errors::failure(status, &value));
    }
    Ok(value)
}

fn parse_cached_session(before: &state::Snapshot, binding: &str) -> Option<MaasSession> {
    if !before.compatible || before.value["binding"].as_str() != Some(binding) {
        return None;
    }
    let access_token = before.value["accessToken"].as_str()?.trim();
    let base_url = normalize_base_url(before.value["baseUrl"].as_str()?).ok()?;
    let session_id = before.value["sessionId"].as_str()?.trim();
    let expires_at_ms = before.value["expiresAtMs"].as_i64()?;
    let ttl_ms = before.value["ttlMs"].as_i64().unwrap_or(0);
    if access_token.is_empty() || session_id.is_empty() || expires_at_ms <= 0 {
        return None;
    }
    Some(MaasSession {
        access_token: access_token.to_string(),
        base_url,
        session_id: session_id.to_string(),
        expires_at_ms,
        ttl_ms,
    })
}

fn session_fresh(session: &MaasSession, now: i64) -> bool {
    let slack = if session.ttl_ms > 0 {
        (session.ttl_ms / 2).min(endpoints::MAAS_REFRESH_SLACK_MS).max(60_000)
    } else {
        endpoints::MAAS_REFRESH_SLACK_MS
    };
    session.expires_at_ms.saturating_sub(now) > slack
}

fn store_session(binding: &str, session: &MaasSession) -> Result<()> {
    let payload = json!({
        "binding": binding,
        "accessToken": session.access_token,
        "baseUrl": session.base_url,
        "sessionId": session.session_id,
        "expiresAtMs": session.expires_at_ms,
        "ttlMs": session.ttl_ms,
    });
    for _ in 0..2 {
        let before = state::get(state::Scope::Account, SESSION_STATE_KEY, 1)?;
        if state::compare_exchange(
            state::Scope::Account,
            SESSION_STATE_KEY,
            1,
            before.revision,
            payload.clone(),
            0,
        )? {
            return Ok(());
        }
    }
    Ok(())
}

fn exchange_session(current: &MaasSession) -> Option<MaasSession> {
    if current.ttl_ms <= 0 {
        return None;
    }
    let url = format!("{}{}", current.base_url, endpoints::MAAS_EXCHANGE_PATH);
    let headers = json!({
        "User-Agent": endpoints::MAAS_USER_AGENT,
        "Accept": "application/json",
        "Content-Type": "application/json",
        "Authorization": format!("Bearer {}", current.access_token),
    });
    let body = json!({ "ttl_ms": current.ttl_ms });
    let response = http::open_timeout("POST", &url, headers, Some(&body), 15_000).ok()?;
    let status = response.status;
    let content_type = response.headers["content-type"]
        .as_str()
        .unwrap_or("")
        .to_ascii_lowercase();
    let bytes = response.bytes(1024 * 1024).ok()?;
    if !(200..300).contains(&status) || response_is_html(&content_type, &bytes) {
        return None;
    }
    let value: Value = serde_json::from_slice(&bytes).ok()?;
    let data = client::unwrap_data(&value);
    let access_token = data["access_token"].as_str()?.trim();
    if access_token.is_empty() || access_token.len() > endpoints::MAX_TOKEN {
        return None;
    }
    let expires_at_ms = util::integer(&data["expires_at_ms"])
        .or_else(|| util::timestamp(&data["expires_at"]))
        .filter(|value| *value > 0)?;
    Some(MaasSession {
        access_token: access_token.to_string(),
        base_url: current.base_url.clone(),
        session_id: current.session_id.clone(),
        expires_at_ms,
        ttl_ms: current.ttl_ms,
    })
}

fn mint_session(snapshot: &account::Snapshot, previous_id: Option<&str>) -> Result<MaasSession> {
    account::unchanged(snapshot)?;
    let requested_id = match previous_id.filter(|id| !id.is_empty() && id.len() <= 200) {
        Some(id) => id.to_string(),
        None => util::uuid()?,
    };
    let url = client::url(endpoints::DESKTOP_SESSIONS)?;
    let mut headers = desktop_headers(&snapshot.credentials.access)?;
    headers["Content-Type"] = json!("application/json");
    let body = json!({ "session_id": requested_id });
    let response = http::open_timeout("POST", &url, headers, Some(&body), 20_000)
        .map_err(|error| client::transport(error, "MaaS 会话签发"))?;
    let status = response.status;
    let content_type = response.headers["content-type"]
        .as_str()
        .unwrap_or("")
        .to_ascii_lowercase();
    let bytes = response
        .bytes(1024 * 1024)
        .map_err(|error| client::transport(error, "MaaS 会话签发"))?;
    account::unchanged(snapshot)?;
    if response_is_html(&content_type, &bytes) {
        return Err(Error::http(
            502,
            "千问办公 MaaS 签发返回了校验页面而非 JSON，请检查客户端标识或网络环境",
        ));
    }
    let value: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    if !(200..300).contains(&status) {
        return Err(errors::failure(status, &value));
    }
    if !value.is_object() {
        return Err(Error::http(502, "千问办公 MaaS 签发未返回有效 JSON 对象"));
    }
    if errors::has_error(&value) {
        return Err(errors::failure(status, &value));
    }
    let data = client::unwrap_data(&value);
    let access_token = data["access_token"]
        .as_str()
        .map(str::trim)
        .filter(|token| !token.is_empty() && token.len() <= endpoints::MAX_TOKEN)
        .ok_or_else(|| Error::http(502, "千问办公 MaaS 签发响应缺少访问凭据"))?;
    let base_url = data["base_url"]
        .as_str()
        .ok_or_else(|| Error::http(502, "千问办公 MaaS 签发响应缺少服务地址"))
        .and_then(normalize_base_url)?;
    let returned_id = data["session_id"].as_str().map(str::trim).unwrap_or("");
    if !returned_id.is_empty() && !returned_id.eq_ignore_ascii_case(&requested_id) {
        return Err(Error::http(502, "千问办公 MaaS 签发返回的会话编号与请求不一致"));
    }
    let now = util::now()?;
    let ttl_ms = util::integer(&data["ttl_ms"])
        .filter(|ttl| *ttl > 0)
        .unwrap_or(endpoints::MAAS_FALLBACK_TTL_MS);
    let expires_at_ms = util::integer(&data["expires_at_ms"])
        .filter(|at| *at > now)
        .or_else(|| util::timestamp(&data["expires_at"]).filter(|at| *at > now))
        .unwrap_or_else(|| now.saturating_add(ttl_ms));
    Ok(MaasSession {
        access_token: access_token.to_string(),
        base_url,
        session_id: if returned_id.is_empty() {
            requested_id
        } else {
            returned_id.to_string()
        },
        expires_at_ms,
        ttl_ms,
    })
}

fn resolve_session(snapshot: &account::Snapshot, force: bool) -> Result<MaasSession> {
    let binding = snapshot.credentials.binding();
    let now = util::now()?;
    if !force {
        let before = state::get(state::Scope::Account, SESSION_STATE_KEY, 1)?;
        if let Some(cached) = parse_cached_session(&before, &binding) {
            if session_fresh(&cached, now) {
                account::unchanged(snapshot)?;
                return Ok(cached);
            }
        }
    }
    let _lock = AccountLock::acquire()?;
    account::unchanged(snapshot)?;
    let now = util::now()?;
    let before = state::get(state::Scope::Account, SESSION_STATE_KEY, 1)?;
    let existing = parse_cached_session(&before, &binding);
    if !force {
        if let Some(cached) = existing.as_ref() {
            if session_fresh(cached, now) {
                return Ok(cached.clone());
            }
            if cached.expires_at_ms > now {
                if let Some(exchanged) = exchange_session(cached) {
                    account::unchanged(snapshot)?;
                    let _ = store_session(&binding, &exchanged);
                    return Ok(exchanged);
                }
            }
        }
    }
    let previous_id = if force {
        existing.as_ref().map(|item| item.session_id.as_str())
    } else {
        None
    };
    let minted = mint_session(snapshot, previous_id)?;
    account::unchanged(snapshot)?;
    let _ = store_session(&binding, &minted);
    Ok(minted)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum MaasProtocol {
    Chat,
    Anthropic,
    Responses,
}

impl MaasProtocol {
    fn from_format(format: &str) -> Self {
        match format.trim().to_ascii_lowercase().as_str() {
            "anthropic/messages" | "anthropic" | "messages" => Self::Anthropic,
            "openai/responses" | "responses" => Self::Responses,
            _ => Self::Chat,
        }
    }

    fn converter_kind(self) -> &'static str {
        match self {
            Self::Chat => "chat",
            Self::Anthropic => "anthropic",
            Self::Responses => "responses",
        }
    }

    fn path(self) -> &'static str {
        match self {
            Self::Chat => endpoints::MAAS_CHAT_PATH,
            Self::Anthropic => endpoints::MAAS_MESSAGES_PATH,
            Self::Responses => endpoints::MAAS_RESPONSES_PATH,
        }
    }
}

#[derive(Default)]
struct StreamEvidence {
    choices: BTreeMap<u64, bool>,
    anthropic_started: bool,
    anthropic_stop: bool,
    responses_done: bool,
    productive: bool,
}

impl StreamEvidence {
    fn inspect(&mut self, event: &str, kind: MaasProtocol) -> Result<bool> {
        let trimmed = event.trim();
        if trimmed == "[DONE]" {
            if kind == MaasProtocol::Chat
                && (self.choices.is_empty() || !self.choices.values().all(|done| *done))
            {
                return Err(Error::http(
                    502,
                    "千问办公 MaaS 响应结束但缺少完整结束原因，未伪造成功",
                ));
            }
            return Ok(true);
        }
        let value: Value = serde_json::from_str(trimmed)
            .map_err(|_| Error::http(502, "千问办公 MaaS 流式事件不是有效 JSON"))?;
        if value.get("error").is_some_and(|err| !err.is_null()) || value["type"] == "error" {
            let status = util::integer(&value["error"]["status"])
                .or_else(|| util::integer(&value["status"]))
                .and_then(|s| u16::try_from(s).ok())
                .unwrap_or(502);
            return Err(errors::failure(status, &value));
        }
        match kind {
            MaasProtocol::Chat => {
                if let Some(choices) = value["choices"].as_array() {
                    for (pos, choice) in choices.iter().enumerate() {
                        let index = choice["index"].as_u64().unwrap_or(pos as u64);
                        if let Some(reason) = choice["finish_reason"]
                            .as_str()
                            .filter(|reason| !reason.trim().is_empty())
                        {
                            if reason == "content_filter" {
                                return Err(errors::failure(
                                    400,
                                    &json!({ "code": "content_filter" }),
                                ));
                            }
                            self.choices.insert(index, true);
                        } else {
                            self.choices.entry(index).or_insert(false);
                        }
                        let delta = &choice["delta"];
                        self.productive |= delta["content"]
                            .as_str()
                            .is_some_and(|text| !text.is_empty())
                            || delta["reasoning_content"]
                                .as_str()
                                .is_some_and(|text| !text.is_empty())
                            || delta["tool_calls"]
                                .as_array()
                                .is_some_and(|items| !items.is_empty());
                    }
                } else if value.get("usage").is_none() {
                    return Err(Error::http(502, "千问办公 MaaS 响应缺少 choices"));
                }
            }
            MaasProtocol::Anthropic => {
                let kind_name = value["type"].as_str().unwrap_or("");
                if kind_name == "message_start" {
                    self.anthropic_started = true;
                } else if kind_name == "content_block_delta" || kind_name == "content_block_start" {
                    self.productive = true;
                } else if kind_name == "message_delta" {
                    if value["delta"]["stop_reason"]
                        .as_str()
                        .is_some_and(|reason| !reason.trim().is_empty())
                    {
                        self.anthropic_stop = true;
                    }
                } else if kind_name == "message_stop" {
                    if !self.anthropic_started || !self.anthropic_stop {
                        return Err(Error::http(
                            502,
                            "千问办公 MaaS Messages 流缺少完整开始或结束事件",
                        ));
                    }
                    return Ok(true);
                }
            }
            MaasProtocol::Responses => {
                let kind_name = value["type"].as_str().unwrap_or("");
                if kind_name.contains("delta") || kind_name == "response.output_item.added" {
                    self.productive = true;
                }
                if matches!(kind_name, "response.completed" | "response.incomplete") {
                    self.responses_done = true;
                    return Ok(true);
                }
                if kind_name == "response.failed" {
                    return Err(errors::failure(502, &value));
                }
            }
        }
        Ok(false)
    }
}

struct StreamOutput {
    started: bool,
    complete: bool,
    decoder: SseDecoder,
}

impl StreamOutput {
    fn new() -> Self {
        Self {
            started: false,
            complete: false,
            decoder: SseDecoder::default(),
        }
    }

    fn emit(&mut self, bytes: &[u8], snapshot: &account::Snapshot) -> Result<()> {
        for event in self.decoder.push(bytes)? {
            if self.complete {
                return Err(Error::http(502, "千问办公 MaaS 转换器在结束后仍返回内容"));
            }
            if event.trim() == "[DONE]" {
                self.complete = true;
            } else {
                let value: Value = serde_json::from_str(&event)
                    .map_err(|_| Error::http(502, "千问办公 MaaS 返回了无效流式 JSON"))?;
                if value.get("error").is_some_and(|err| !err.is_null()) {
                    return Err(errors::failure(502, &value));
                }
            }
            account::unchanged(snapshot)?;
            if !self.started {
                sdk::stream_head(200)?;
                self.started = true;
            }
            sdk::stream_bytes(format!("data: {event}\n\n").as_bytes())?;
        }
        Ok(())
    }
}

struct Failure {
    error: Error,
    started: bool,
    auth_rejected: bool,
}

fn consume(
    mut response: http::Response,
    kind: MaasProtocol,
    model_name: &str,
    snapshot: &account::Snapshot,
) -> std::result::Result<(), Failure> {
    let status = response.status;
    let content_type = response.headers["content-type"]
        .as_str()
        .unwrap_or("")
        .to_ascii_lowercase();
    if !(200..300).contains(&status)
        || content_type.contains("json")
        || content_type.contains("html")
    {
        let bytes = response.bytes(1024 * 1024).map_err(|error| Failure {
            error: client::transport(error, "MaaS 对话"),
            started: false,
            auth_rejected: false,
        })?;
        if response_is_html(&content_type, &bytes) {
            return Err(Failure {
                error: Error::http(
                    502,
                    "千问办公 MaaS 对话返回了校验页面而非模型流，请检查客户端标识或网络环境",
                ),
                started: false,
                auth_rejected: false,
            });
        }
        let value = serde_json::from_slice(&bytes).unwrap_or_else(|_| {
            json!(String::from_utf8_lossy(&bytes)
                .chars()
                .take(16 * 1024)
                .collect::<String>())
        });
        let err = errors::failure(status, &value);
        return Err(Failure {
            auth_rejected: status == 401 || err.code.as_deref() == Some("qwenwork_auth_expired"),
            error: err,
            started: false,
        });
    }

    let mut output = StreamOutput::new();
    let result = (|| -> Result<()> {
        let mut converter = protocol::Converter::new(kind.converter_kind(), model_name)?;
        let mut upstream = SseDecoder::default();
        let mut evidence = StreamEvidence::default();
        let mut terminal = false;
        while let Some(bytes) = response
            .read()
            .map_err(|error| client::transport(error, "MaaS 对话"))?
        {
            account::unchanged(snapshot)?;
            for event in upstream.push(&bytes)? {
                if terminal {
                    continue;
                }
                terminal = evidence.inspect(&event, kind)?;
                let converted = converter.push(format!("data: {event}\n\n").as_bytes())?;
                output.emit(&converted, snapshot)?;
            }
            if terminal {
                break;
            }
        }
        if !terminal {
            for event in upstream.push(b"\n\n")? {
                if terminal {
                    continue;
                }
                terminal = evidence.inspect(&event, kind)?;
                let converted = converter.push(format!("data: {event}\n\n").as_bytes())?;
                output.emit(&converted, snapshot)?;
            }
        }
        if !terminal {
            let chat_finished = kind == MaasProtocol::Chat
                && !evidence.choices.is_empty()
                && evidence.choices.values().all(|done| *done);
            if !chat_finished {
                return Err(Error::http(
                    502,
                    "千问办公 MaaS 上游流提前中断，未收到完整结束事件",
                ));
            }
        }
        let tail = converter.finish()?;
        output.emit(&tail, snapshot)?;
        output.emit(b"\n\n", snapshot)?;
        if !output.complete {
            return Err(Error::http(502, "千问办公 MaaS 响应缺少完整结束标记"));
        }
        account::unchanged(snapshot)
    })();

    if let Err(error) = result {
        if output.started {
            if let Err(send) = sdk::stream_event(&errors::event(&error)) {
                return Err(Failure {
                    error: send,
                    started: true,
                    auth_rejected: false,
                });
            }
        }
        return Err(Failure {
            error,
            started: output.started,
            auth_rejected: false,
        });
    }
    Ok(())
}

pub fn forward(
    body: &Value,
    model_name: &str,
    model: &Value,
    snapshot: &mut account::Snapshot,
) -> Result<()> {
    let format = model["config"]["format"]
        .as_str()
        .unwrap_or("openai/chat-completions");
    let kind = MaasProtocol::from_format(format);
    let upstream_model = model["upstreamKey"]
        .as_str()
        .filter(|value| !value.is_empty())
        .unwrap_or(model_name);

    let mut base_chat = body.clone();
    base_chat["model"] = json!(upstream_model);
    base_chat["stream"] = json!(true);
    let payload = match kind {
        MaasProtocol::Chat => base_chat,
        MaasProtocol::Anthropic => protocol::request("anthropic", &base_chat, upstream_model)?,
        MaasProtocol::Responses => protocol::request("responses", &base_chat, upstream_model)?,
    };

    let mut force_mint = false;
    let mut renewed_oauth = false;
    let mut retried_maas = false;
    loop {
        account::unchanged(snapshot)?;
        let maas = match resolve_session(snapshot, force_mint) {
            Ok(session) => session,
            Err(error)
                if (error.status == Some(401)
                    || error.code.as_deref() == Some("qwenwork_auth_expired"))
                    && !renewed_oauth
                    && snapshot.credentials.can_refresh() =>
            {
                renewed_oauth = true;
                let original = snapshot.credentials.binding();
                *snapshot = refresh::ensure(true)?;
                if snapshot.credentials.binding() != original {
                    return Err(account::changed());
                }
                force_mint = true;
                continue;
            }
            Err(error) => return Err(error),
        };
        let url = format!("{}{}", maas.base_url, kind.path());
        let mut headers = json!({
            "User-Agent": endpoints::MAAS_USER_AGENT,
            "Authorization": format!("Bearer {}", maas.access_token),
            "Content-Type": "application/json",
            "Accept": "text/event-stream",
            "Accept-Encoding": "identity",
            "Cache-Control": "no-cache",
            "X-Session-Id": maas.session_id,
        });
        if kind == MaasProtocol::Anthropic {
            headers["anthropic-version"] = json!("2023-06-01");
        }
        account::unchanged(snapshot)?;
        let response = http::open_json_resource("POST", &url, headers, &payload, MAX_MAAS_BODY)
            .map_err(|error| client::transport(error, "MaaS 对话"))?;
        match consume(response, kind, model_name, snapshot) {
            Ok(()) => return Ok(()),
            Err(Failure {
                error,
                started: true,
                ..
            }) => return Err(error),
            Err(Failure {
                error,
                started: false,
                auth_rejected,
            }) => {
                if auth_rejected && !retried_maas {
                    retried_maas = true;
                    force_mint = true;
                    continue;
                }
                return Err(error);
            }
        }
    }
}
