//! 官方国内请求身份分层，不把聊天头、匿名登录头和Cookie混用；随机只由宿主提供。
use super::{account, endpoints, util};
use agent2api_wasm_sdk::{
    self as sdk, json,
    state::{self, Scope},
    Error, Result, Value,
};

const TRACKING_KEY: &str = "cn-chat-tracking";
const TRACKING_TTL_MS: i64 = 7 * 86_400_000;
const TRACKING_TOUCH_MS: i64 = 3_600_000;
const TRACKING_MAX_ENTRIES: usize = 256;

pub fn auth(secret: &Value) -> Value {
    let mut headers = json!({});
    let token = util::text(secret, &["accessToken"]);
    if !token.is_empty() {
        headers["Authorization"] = json!(format!("Bearer {token}"));
    }
    for (key, header) in [
        ("uid", "X-User-Id"),
        ("enterpriseId", "X-Enterprise-Id"),
        ("domain", "X-Domain"),
        ("departmentFullName", "X-Department-Info"),
    ] {
        let value = util::text(secret, &[key]);
        if !value.is_empty() {
            headers[header] = json!(value);
        }
    }
    if let Some(enterprise) = headers.get("X-Enterprise-Id").cloned() {
        headers["X-Tenant-Id"] = enterprise;
    }
    headers
}
fn apply_device_headers(
    headers: &mut Value,
    device_id: Option<&str>,
    machine_id: Option<&str>,
    prefix: &str,
) {
    if let Some(id) = device_id.map(str::trim).filter(|s| !s.is_empty()) {
        let short: String = id.chars().filter(|c| c.is_ascii_alphanumeric()).take(8).collect();
        headers["X-Device-Id"] = json!(id);
        headers["X-Channel-Device-Id"] = json!(id);
        headers["X-Device-Name"] = json!(if short.is_empty() {
            if prefix == "linux" {
                "codebuddy-cli".to_string()
            } else {
                "workbuddy-desktop".to_string()
            }
        } else {
            format!("{prefix}-{short}")
        });
    }
    if let Some(mid) = machine_id.map(str::trim).filter(|s| !s.is_empty()) {
        headers["X-Machine-Id"] = json!(mid);
    }
}

fn apply_secret_device_headers(headers: &mut Value, secret: &Value) {
    let dev = account::device_id(secret);
    let mid = account::machine_id(secret);
    let prefix = if account::is_cli(secret) { "linux" } else { "win" };
    apply_device_headers(
        headers,
        (!dev.is_empty()).then_some(dev.as_str()),
        (!mid.is_empty()).then_some(mid.as_str()),
        prefix,
    );
}

pub fn framework(secret: &Value) -> Result<Value> {
    framework_with(secret, &mut util::message_id)
}
fn framework_with(secret: &Value, next_id: &mut impl FnMut() -> Result<String>) -> Result<Value> {
    let mut headers = auth(secret);
    if account::is_cli(secret) {
        merge(
            &mut headers,
            json!({
                "Accept": "application/json, text/plain, */*",
                "X-Requested-With": "XMLHttpRequest",
                "X-Request-ID": next_id()?,
                "X-Product": "SaaS",
                "User-Agent": endpoints::CLI_UA,
                "X-Client-Version": endpoints::CLI_VERSION,
                "X-Client-Platform": "linux",
                "X-Client-Product": "CodeBuddy"
            }),
        );
        if headers["X-Domain"].is_null() {
            headers["X-Domain"] = json!(endpoints::CLI_DOMAIN);
        }
        apply_secret_device_headers(&mut headers, secret);
        return Ok(headers);
    }
    merge(
        &mut headers,
        json!({ "Accept": "application/json, text/plain, */*", "X-Requested-With": "XMLHttpRequest",
        "X-Request-ID": next_id()?, "X-Product": "SaaS", "User-Agent": endpoints::UA }),
    );
    if !util::text(secret, &["accessToken"]).is_empty() && headers["X-Domain"].is_null() {
        headers["X-Domain"] = json!("www.workbuddy.cn");
    }
    apply_secret_device_headers(&mut headers, secret);
    Ok(headers)
}

/// 媒体端点（/v2/images/*）出站头：沿用完整对话身份头，并补齐 Accept 与企业/API-Key 媒体头，避免上游返回 502。
pub fn media(secret: &Value) -> Result<Value> {
    media_with(secret, &mut util::message_id)
}
fn media_with(secret: &Value, next_id: &mut impl FnMut() -> Result<String>) -> Result<Value> {
    let mut headers = chat_with(secret, next_id)?;
    headers["Accept"] = json!("application/json, text/plain, */*");
    let enterprise = util::text(secret, &["enterpriseId"]);
    if enterprise.is_empty() {
        headers["X-No-Enterprise-Id"] = json!("1");
    } else {
        headers["X-Enterprise-Id"] = json!(enterprise);
        headers["X-Tenant-Id"] = json!(enterprise);
    }
    if let Some(token) = secret["accessToken"]
        .as_str()
        .filter(|token| token.starts_with("ck_") || token.starts_with("pt_"))
    {
        headers["X-API-Key"] = json!(token);
    }
    Ok(headers)
}

pub fn refresh(secret: &Value) -> Result<Value> {
    refresh_with(secret, &mut util::message_id)
}
fn refresh_with(secret: &Value, next_id: &mut impl FnMut() -> Result<String>) -> Result<Value> {
    if account::is_cli(secret) {
        let mut headers = json!({
            "Accept": "application/json, text/plain, */*",
            "X-Requested-With": "XMLHttpRequest",
            "User-Agent": endpoints::CLI_UA,
            "X-Product": "SaaS",
            "X-Client-Version": endpoints::CLI_VERSION,
            "X-Client-Platform": "linux",
            "X-Client-Product": "CodeBuddy",
            "X-Request-ID": next_id()?,
            "X-Auth-Refresh-Source": "plugin"
        });
        let domain = util::text(secret, &["domain"]);
        headers["X-Domain"] = json!(if domain.is_empty() {
            endpoints::CLI_DOMAIN
        } else {
            &domain
        });
        let enterprise = util::text(secret, &["enterpriseId"]);
        if !enterprise.is_empty() {
            headers["X-Enterprise-Id"] = json!(enterprise);
            headers["X-Tenant-Id"] = json!(enterprise);
        }
        apply_secret_device_headers(&mut headers, secret);
        return Ok(headers);
    }
    let mut headers = framework_with(secret, next_id)?;
    headers["X-Auth-Refresh-Source"] = json!("plugin");
    if headers["X-Domain"].is_null() {
        headers["X-Domain"] = json!("www.workbuddy.cn");
    }
    Ok(headers)
}
pub fn billing(secret: &Value, accept_language: bool) -> Result<Value> {
    billing_with(secret, accept_language, &mut util::message_id)
}
fn billing_with(
    secret: &Value,
    accept_language: bool,
    next_id: &mut impl FnMut() -> Result<String>,
) -> Result<Value> {
    let mut headers = framework_with(secret, next_id)?;
    if account::is_cli(secret) {
        headers["X-Client-Platform"] = json!("web");
    }
    if accept_language {
        headers["Accept-Language"] = json!("zh-CN");
    }
    Ok(headers)
}
pub fn login(state: bool, device_id: Option<&str>, machine_id: Option<&str>) -> Result<Value> {
    let mut headers = framework(&Value::Null)?;
    for key in [
        "X-No-Authorization",
        "X-No-User-Id",
        "X-No-Enterprise-Id",
        "X-No-Department-Info",
    ] {
        headers[key] = json!("true");
    }
    if state {
        headers["X-Domain"] = json!("www.workbuddy.cn");
        headers["X-Custom-Channel-Id"] = json!("unknown");
        apply_device_headers(&mut headers, device_id, machine_id, "win");
    }
    Ok(headers)
}
pub fn login_cli(
    state: bool,
    device_id: Option<&str>,
    machine_id: Option<&str>,
) -> Result<Value> {
    login_cli_with(state, device_id, machine_id, &mut util::message_id)
}
fn login_cli_with(
    state: bool,
    device_id: Option<&str>,
    machine_id: Option<&str>,
    next_id: &mut impl FnMut() -> Result<String>,
) -> Result<Value> {
    let mut headers = json!({
        "Accept": "application/json, text/plain, */*",
        "X-Requested-With": "XMLHttpRequest",
        "User-Agent": endpoints::CLI_UA,
        "X-Product": "SaaS",
        "X-Client-Version": endpoints::CLI_VERSION,
        "X-Client-Platform": "linux",
        "X-Client-Product": "CodeBuddy",
        "X-Domain": endpoints::CLI_DOMAIN,
        "X-Request-ID": next_id()?,
        "X-No-Authorization": "true",
        "X-No-User-Id": "true",
        "X-No-Enterprise-Id": "true",
        "X-No-Department-Info": "true"
    });
    if state {
        apply_device_headers(&mut headers, device_id, machine_id, "linux");
    }
    Ok(headers)
}
pub fn login_account(secret: &Value) -> Result<Value> {
    let mut headers = framework(secret)?;
    if headers["X-Domain"].is_null() {
        headers["X-Domain"] = json!(if account::is_cli(secret) {
            endpoints::CLI_DOMAIN
        } else {
            "www.workbuddy.cn"
        });
    }
    Ok(headers)
}
pub fn agent_tool(secret: &Value) -> Result<Value> {
    agent_tool_with(secret, &mut util::message_id)
}
fn agent_tool_with(secret: &Value, next_id: &mut impl FnMut() -> Result<String>) -> Result<Value> {
    if account::is_cli(secret) {
        let mut headers = framework_with(secret, next_id)?;
        merge(
            &mut headers,
            json!({
                "Content-Type": "application/json",
                "Accept": "application/json",
                "X-IDE-Type": "CLI",
                "X-IDE-Name": "CLI",
                "X-IDE-Version": endpoints::CLI_VERSION,
                "X-Private-Data": "false",
                "X-Codebuddy-Request": "1",
                "X-Agent-Intent": "craft",
                "X-Agent-Runtime": "other",
                "X-Agent-Type": "main",
                "X-Agent-Core": "agent-cli",
                "X-Feature-Module": "cli_local",
                "X-Agent-Purpose": "conversation"
            }),
        );
        return Ok(headers);
    }
    let mut headers = chat_with(secret, next_id)?;
    headers["Accept"] = json!("application/json");
    Ok(headers)
}
pub fn chat(secret: &Value) -> Result<Value> {
    chat_with(secret, &mut util::message_id)
}
fn chat_with(secret: &Value, next_id: &mut impl FnMut() -> Result<String>) -> Result<Value> {
    let request = next_id()?;
    let message = next_id()?;
    let trace = next_id()?;
    let span = next_id()?[..16].to_string();
    let conversation = util::uuid_of(&next_id()?);
    let mut headers = auth(secret);
    if account::is_cli(secret) {
        merge(
            &mut headers,
            json!({ "Content-Type": "application/json", "Accept": "text/event-stream",
            "User-Agent": endpoints::CLI_UA, "X-Client-Version": endpoints::CLI_VERSION,
            "X-Client-Platform": "linux", "X-Client-Product": "CodeBuddy",
            "X-IDE-Type": "CLI", "X-IDE-Name": "CLI", "X-IDE-Version": endpoints::CLI_VERSION,
            "X-Product": "SaaS", "X-Codebuddy-Request": "1", "X-Agent-Intent": "craft",
            "X-Agent-Purpose": "conversation", "X-Agent-Type": "main", "X-Agent-Runtime": "other",
            "X-Agent-Core": "agent-cli", "X-Feature-Module": "cli_local",
            "X-Private-Data": "false", "X-Requested-With": "XMLHttpRequest",
            "X-Stainless-Retry-Count": "0", "X-Stainless-Timeout": "1200", "X-Stainless-Lang": "js",
            "X-Stainless-Package-Version": "7.39.0", "X-Stainless-OS": "Linux", "X-Stainless-Arch": "x64",
            "X-Stainless-Runtime": "node", "X-Stainless-Runtime-Version": "v24.21.0",
            "X-Conversation-ID": conversation, "X-Conversation-Request-ID": request, "X-Root-Request-ID": request,
            "X-Conversation-Message-ID": message, "X-Request-ID": message, "X-Trace-ID": trace,
            "traceparent": format!("00-{trace}-{span}-01"), "b3": format!("{trace}-{span}-1"),
            "X-B3-TraceId": trace, "X-B3-SpanId": span, "X-B3-Sampled": "1" }),
        );
        if headers["X-Domain"].is_null() {
            headers["X-Domain"] = json!(endpoints::CLI_DOMAIN);
        }
        apply_secret_device_headers(&mut headers, secret);
        return Ok(headers);
    }
    merge(
        &mut headers,
        json!({ "Content-Type": "application/json", "Accept": "text/event-stream",
        "User-Agent": endpoints::UA, "X-IDE-Type": "WorkBuddy", "X-IDE-Name": "WorkBuddy", "X-IDE-Version": endpoints::VERSION,
        "X-Product": "SaaS", "X-Agent-Intent": "craft", "X-Agent-Purpose": "conversation", "X-Agent-Type": "main",
        "X-Agent-Runtime": "local-agent", "X-Private-Data": "true", "X-Requested-With": "XMLHttpRequest",
        "X-Stainless-Retry-Count": "0", "X-Stainless-Timeout": "1200", "X-Stainless-Lang": "js",
        "X-Stainless-Package-Version": "7.39.0", "X-Stainless-OS": "Windows", "X-Stainless-Arch": "x64",
        "X-Stainless-Runtime": "node", "X-Stainless-Runtime-Version": "v22.21.1",
        "X-Conversation-ID": conversation, "X-Conversation-Request-ID": request, "X-Root-Request-ID": request,
        "X-Conversation-Message-ID": message, "X-Request-ID": message, "X-Trace-ID": trace,
        "traceparent": format!("00-{trace}-{span}-01"), "b3": format!("{trace}-{span}-1"),
        "X-B3-TraceId": trace, "X-B3-SpanId": span, "X-B3-Sampled": "1" }),
    );
    if headers["X-Domain"].is_null() {
        headers["X-Domain"] = json!("www.workbuddy.cn");
    }
    apply_secret_device_headers(&mut headers, secret);
    Ok(headers)
}
/// 跨轮保持同一 X-Conversation-ID，并在工具续接时保留同一用户轮次标识以稳定命中上游前缀缓存。
/// 新宿主传入 64 位十六进制 `workbuddyCaller` 以隔离不同调用方；旧宿主缺失时回退为空串保持粘性兼容。
/// `body` 由调用方按值持有，这里只借用，不复制整段历史。
pub fn conversation(secret: &Value, params: &Value, body: &Value) -> Result<Value> {
    conversation_with(secret, params, body, &mut util::message_id, tracking_salt)
}
fn conversation_with(
    secret: &Value,
    params: &Value,
    body: &Value,
    next_id: &mut impl FnMut() -> Result<String>,
    resolve_salt: impl FnOnce(&str) -> Result<String>,
) -> Result<Value> {
    let mut headers = chat_with(secret, next_id)?;
    let caller = params["workbuddyCaller"]
        .as_str()
        .filter(|caller| caller.len() == 64 && caller.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .unwrap_or("");
    let session = params["session"]
        .as_str()
        .filter(|session| !session.is_empty());
    let messages = body["messages"].as_array();
    let first =
        messages.and_then(|messages| messages.iter().find(|message| message["role"] == "user"));
    if session.is_some() || first.is_some() {
        let authority = account::authority(secret);
        let key = tracking_key(
            caller,
            &authority,
            session,
            if session.is_none() { first } else { None },
        )?;
        let salt = resolve_salt(&key)?;
        let conversation = util::uuid_of(&util::hash(&format!("cn-conversation:{salt}"))[..32]);
        // 本轮最后的用户消息之后是助手/工具续接，续接时不得改掉原用户轮次标识。
        let history = messages.map(|messages| {
            let end = messages
                .iter()
                .rposition(|message| message["role"] == "user");
            &messages[..end.map(|end| end + 1).unwrap_or(messages.len())]
        });
        let turn = &turn_digest(&salt, history)?[..32];
        headers["X-Conversation-ID"] = json!(conversation);
        headers["X-Conversation-Request-ID"] = json!(turn);
        headers["X-Root-Request-ID"] = json!(turn);
    }
    Ok(headers)
}
/// 边写边摘要构造追踪键，与 `json!({ "authority", "caller", "first", "session" })`
/// 的序列化字节一致，避免对含大图的首条用户消息产生深拷贝。
fn tracking_key(
    caller: &str,
    authority: &Value,
    session: Option<&str>,
    first: Option<&Value>,
) -> Result<String> {
    use std::io::Write;
    let failed = || Error::new("国内会话追踪键摘要失败");
    let mut hasher = util::Hasher::new();
    hasher.write_all(b"{\"authority\":").map_err(|_| failed())?;
    serde_json::to_writer(&mut hasher, authority).map_err(|_| failed())?;
    hasher.write_all(b",\"caller\":").map_err(|_| failed())?;
    serde_json::to_writer(&mut hasher, caller).map_err(|_| failed())?;
    hasher.write_all(b",\"first\":").map_err(|_| failed())?;
    match first {
        Some(first) => serde_json::to_writer(&mut hasher, first).map_err(|_| failed())?,
        None => hasher.write_all(b"null").map_err(|_| failed())?,
    }
    hasher.write_all(b",\"session\":").map_err(|_| failed())?;
    match session {
        Some(session) => serde_json::to_writer(&mut hasher, session).map_err(|_| failed())?,
        None => hasher.write_all(b"null").map_err(|_| failed())?,
    }
    hasher.write_all(b"}").map_err(|_| failed())?;
    Ok(hasher.finish())
}
/// 轮次摘要的输入与 `json!({ "salt": salt, "history": history })` 序列化时 BTreeMap 排序
/// （history 在前）逐字节一致；边写边摘要，不把整段历史复制成第二份 Value 与字符串。
fn turn_digest(salt: &str, history: Option<&[Value]>) -> Result<String> {
    use std::io::Write;
    let failed = || Error::new("国内会话轮次摘要失败");
    let mut hasher = util::Hasher::new();
    hasher.write_all(b"{\"history\":").map_err(|_| failed())?;
    match history {
        Some(history) => serde_json::to_writer(&mut hasher, history).map_err(|_| failed())?,
        None => hasher.write_all(b"null").map_err(|_| failed())?,
    }
    hasher.write_all(b",\"salt\":").map_err(|_| failed())?;
    serde_json::to_writer(&mut hasher, salt).map_err(|_| failed())?;
    hasher.write_all(b"}").map_err(|_| failed())?;
    Ok(hasher.finish())
}
fn tracking_salt(key: &str) -> Result<String> {
    tracking_salt_with(
        key,
        sdk::now,
        || state::get(Scope::Account, TRACKING_KEY, 1),
        |revision, value| {
            state::compare_exchange(Scope::Account, TRACKING_KEY, 1, revision, value, 0)
        },
        || util::random_hex(16),
    )
}
fn tracking_salt_with(
    key: &str,
    mut now_fn: impl FnMut() -> i64,
    mut get_state: impl FnMut() -> Result<state::Snapshot>,
    mut cas_state: impl FnMut(u64, Value) -> Result<bool>,
    mut random_salt: impl FnMut() -> Result<String>,
) -> Result<String> {
    for _ in 0..5 {
        let before = get_state()?;
        if !before.compatible {
            return Err(Error::http(409, "国内会话追踪状态版本已变化"));
        }
        let now = now_fn();
        let mut entries = before.value["entries"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let before_len = entries.len();
        entries.retain(|entry| {
            entry["at"]
                .as_i64()
                .is_some_and(|at| at <= now && now.saturating_sub(at) < TRACKING_TTL_MS)
        });
        let pruned = entries.len() < before_len;
        let salt = if let Some(entry) = entries.iter_mut().find(|entry| entry["key"] == key) {
            let salt = entry["salt"]
                .as_str()
                .filter(|salt| {
                    salt.len() == 32 && salt.bytes().all(|byte| byte.is_ascii_hexdigit())
                })
                .ok_or_else(|| Error::http(409, "国内会话追踪数据无效"))?
                .to_string();
            let touched = entry["at"].as_i64().unwrap_or(0);
            // 1 小时内已触达且无过期项待清理时直接复用已持久化的盐，避免高频轮次产生无谓 CAS 冲突。
            if !pruned && now.saturating_sub(touched) < TRACKING_TOUCH_MS {
                return Ok(salt);
            }
            entry["at"] = json!(now);
            salt
        } else {
            let salt = random_salt()?;
            while entries.len() >= TRACKING_MAX_ENTRIES {
                entries.remove(0);
            }
            entries.push(json!({ "key": key, "salt": salt, "at": now }));
            salt
        };
        // 只保存摘要、随机盐和时间；不保存鉴权头、会话原文或工具结果。
        if cas_state(before.revision, json!({ "entries": entries }))? {
            return Ok(salt);
        }
    }
    Err(Error::http(409, "国内会话追踪正在更新，未发送请求"))
}
pub fn merge(target: &mut Value, fields: Value) {
    if let (Some(target), Some(fields)) = (target.as_object_mut(), fields.as_object()) {
        target.extend(fields.clone());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};

    struct MockStore {
        revision: Cell<u64>,
        value: RefCell<Value>,
        compatible: Cell<bool>,
        fail_cas_times: Cell<usize>,
        writes: Cell<usize>,
        salt_seq: Cell<u64>,
        id_seq: Cell<u64>,
        now: Cell<i64>,
    }

    impl MockStore {
        fn new(now: i64) -> Self {
            Self {
                revision: Cell::new(0),
                value: RefCell::new(Value::Null),
                compatible: Cell::new(true),
                fail_cas_times: Cell::new(0),
                writes: Cell::new(0),
                salt_seq: Cell::new(0),
                id_seq: Cell::new(0),
                now: Cell::new(now),
            }
        }
        fn next_id(&self) -> Result<String> {
            let n = self.id_seq.get() + 1;
            self.id_seq.set(n);
            Ok(format!("{n:032x}"))
        }
        fn next_salt(&self) -> Result<String> {
            let n = self.salt_seq.get() + 1;
            self.salt_seq.set(n);
            Ok(format!("{n:032x}"))
        }
        fn resolve(&self, key: &str) -> Result<String> {
            tracking_salt_with(
                key,
                || self.now.get(),
                || {
                    Ok(state::Snapshot {
                        revision: self.revision.get(),
                        schema: 1,
                        value: self.value.borrow().clone(),
                        compatible: self.compatible.get(),
                    })
                },
                |expected, next| {
                    if self.fail_cas_times.get() > 0 {
                        self.fail_cas_times.set(self.fail_cas_times.get() - 1);
                        return Ok(false);
                    }
                    if expected != self.revision.get() {
                        return Ok(false);
                    }
                    self.revision.set(self.revision.get() + 1);
                    *self.value.borrow_mut() = next;
                    self.writes.set(self.writes.get() + 1);
                    Ok(true)
                },
                || self.next_salt(),
            )
        }
        fn headers(&self, secret: &Value, params: &Value, body: &Value) -> Result<Value> {
            conversation_with(secret, params, body, &mut || self.next_id(), |key| {
                self.resolve(key)
            })
        }
    }

    fn cn_secret(domain: Option<&str>) -> Value {
        let mut s = json!({
            "uid": "u-1001",
            "accessToken": "tok-secret-123456",
            "endpoint": "https://www.workbuddy.cn"
        });
        if let Some(d) = domain {
            s["domain"] = json!(d);
        }
        s
    }

    #[test]
    fn media_headers_reuse_chat_identity_and_add_media_markers() {
        let mut next = || Ok("0".repeat(32));
        let headers = media_with(&cn_secret(None), &mut next).unwrap();
        assert_eq!(headers["Accept"], "application/json, text/plain, */*");
        assert_eq!(headers["X-Requested-With"], "XMLHttpRequest");
        assert_eq!(headers["X-No-Enterprise-Id"], "1");
        assert_eq!(headers["X-IDE-Type"], "WorkBuddy");
        assert_eq!(headers["X-Agent-Intent"], "craft");
        assert_eq!(headers["Content-Type"], "application/json");

        let mut enterprise = cn_secret(None);
        enterprise["enterpriseId"] = json!("ent-7");
        let headers = media_with(&enterprise, &mut || Ok("0".repeat(32))).unwrap();
        assert_eq!(headers["X-Enterprise-Id"], "ent-7");
        assert_eq!(headers["X-Tenant-Id"], "ent-7");
        assert!(headers.get("X-No-Enterprise-Id").is_none());

        let mut api_key = cn_secret(None);
        api_key["accessToken"] = json!("ck_key_123");
        let headers = media_with(&api_key, &mut || Ok("0".repeat(32))).unwrap();
        assert_eq!(headers["X-API-Key"], "ck_key_123");

        let cli_secret = json!({
            "uid": "u-2002",
            "accessToken": "pt_cli_456",
            "channel": "cli",
            "platform": "CLI",
            "endpoint": "https://copilot.tencent.com"
        });
        let cli_headers = media_with(&cli_secret, &mut || Ok("0".repeat(32))).unwrap();
        assert_eq!(cli_headers["Accept"], "application/json, text/plain, */*");
        assert_eq!(cli_headers["X-IDE-Type"], "CLI");
        assert_eq!(cli_headers["X-No-Enterprise-Id"], "1");
        assert_eq!(cli_headers["X-API-Key"], "pt_cli_456");
    }

    #[test]
    fn x_domain_defaults_to_workbuddy_cn_and_preserves_custom_and_cn_headers() {
        let store = MockStore::new(1_000_000);
        let default_h = chat_with(&cn_secret(None), &mut || store.next_id()).unwrap();
        assert_eq!(default_h["X-Domain"], "www.workbuddy.cn");
        assert_eq!(default_h["User-Agent"], endpoints::UA);
        assert_eq!(default_h["X-Agent-Runtime"], "local-agent");
        assert_eq!(default_h["X-Private-Data"], "true");
        assert_eq!(default_h["X-Product"], "SaaS");
        assert_eq!(default_h["X-IDE-Type"], "WorkBuddy");

        let blank_h = chat_with(&cn_secret(Some("   ")), &mut || store.next_id()).unwrap();
        assert_eq!(blank_h["X-Domain"], "www.workbuddy.cn");

        let custom_h =
            chat_with(&cn_secret(Some("copilot.tencent.com")), &mut || store.next_id()).unwrap();
        assert_eq!(custom_h["X-Domain"], "copilot.tencent.com");
    }

    #[test]
    fn desktop_refresh_includes_auth_refresh_source_and_cli_headers_align_with_codebuddy_cli() {
        let store = MockStore::new(1_000_000);
        let desktop_refresh =
            refresh_with(&cn_secret(None), &mut || store.next_id()).unwrap();
        assert_eq!(desktop_refresh["X-Auth-Refresh-Source"], "plugin");
        assert_eq!(desktop_refresh["User-Agent"], endpoints::UA);
        assert_eq!(desktop_refresh["X-Domain"], "www.workbuddy.cn");
        assert_eq!(desktop_refresh["Authorization"], "Bearer tok-secret-123456");

        let cli_secret = json!({
            "uid": "u-2002",
            "accessToken": "tok-cli-999",
            "channel": "cli",
            "platform": "CLI",
            "endpoint": "https://copilot.tencent.com",
            "enterpriseId": "ent-9"
        });
        let cli_refresh = refresh_with(&cli_secret, &mut || store.next_id()).unwrap();
        assert_eq!(cli_refresh["X-Auth-Refresh-Source"], "plugin");
        assert_eq!(cli_refresh["User-Agent"], endpoints::CLI_UA);
        assert_eq!(cli_refresh["X-Client-Version"], endpoints::CLI_VERSION);
        assert_eq!(cli_refresh["X-Client-Platform"], "linux");
        assert_eq!(cli_refresh["X-Client-Product"], "CodeBuddy");
        assert_eq!(cli_refresh["X-Domain"], endpoints::CLI_DOMAIN);
        assert_eq!(cli_refresh["X-Enterprise-Id"], "ent-9");
        assert!(cli_refresh.get("Authorization").is_none());
        assert!(cli_refresh.get("Origin").is_none());

        let cli_chat = chat_with(&cli_secret, &mut || store.next_id()).unwrap();
        assert_eq!(cli_chat["User-Agent"], endpoints::CLI_UA);
        assert_eq!(cli_chat["Accept"], "text/event-stream");
        assert_eq!(cli_chat["Content-Type"], "application/json");
        assert_eq!(cli_chat["X-IDE-Type"], "CLI");
        assert_eq!(cli_chat["X-IDE-Name"], "CLI");
        assert_eq!(cli_chat["X-IDE-Version"], endpoints::CLI_VERSION);
        assert_eq!(cli_chat["X-Client-Platform"], "linux");
        assert_eq!(cli_chat["X-Client-Product"], "CodeBuddy");
        assert_eq!(cli_chat["X-Stainless-OS"], "Linux");
        assert_eq!(cli_chat["X-Private-Data"], "false");
        assert_eq!(cli_chat["X-Codebuddy-Request"], "1");
        assert_eq!(cli_chat["X-Agent-Runtime"], "other");
        assert_eq!(cli_chat["X-Agent-Core"], "agent-cli");
        assert_eq!(cli_chat["X-Feature-Module"], "cli_local");
        assert_eq!(cli_chat["X-Domain"], endpoints::CLI_DOMAIN);

        let cli_tool = agent_tool_with(&cli_secret, &mut || store.next_id()).unwrap();
        assert_eq!(cli_tool["X-IDE-Type"], "CLI");
        assert_eq!(cli_tool["X-Client-Platform"], "linux");
        assert_eq!(cli_tool["X-Agent-Core"], "agent-cli");

        let cli_bill = billing_with(&cli_secret, true, &mut || store.next_id()).unwrap();
        assert_eq!(cli_bill["X-Client-Platform"], "web");
        assert_eq!(cli_bill["Accept-Language"], "zh-CN");

        let state_h =
            login_cli_with(
                true,
                Some("12345678-1234-4123-8123-1234567890ab"),
                Some("abcdef0123456789abcdef0123456789"),
                &mut || store.next_id(),
            )
            .unwrap();
        assert_eq!(state_h["X-Device-Id"], "12345678-1234-4123-8123-1234567890ab");
        assert_eq!(
            state_h["X-Channel-Device-Id"],
            "12345678-1234-4123-8123-1234567890ab"
        );
        assert_eq!(state_h["X-Device-Name"], "linux-12345678");
        assert_eq!(state_h["X-Machine-Id"], "abcdef0123456789abcdef0123456789");
        assert_eq!(state_h["X-No-Authorization"], "true");

        let poll_h = login_cli_with(false, None, None, &mut || store.next_id()).unwrap();
        assert!(poll_h.get("X-Device-Id").is_none());
        assert!(poll_h.get("X-Channel-Device-Id").is_none());
        assert!(poll_h.get("X-Device-Name").is_none());
        assert!(poll_h.get("X-Machine-Id").is_none());
        assert_eq!(poll_h["X-Client-Platform"], "linux");

        let mut bound_cli = cli_secret.clone();
        bound_cli["deviceId"] = json!("aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee");
        bound_cli["machineId"] = json!("11223344556677889900aabbccddeeff");
        let bound_chat = chat_with(&bound_cli, &mut || store.next_id()).unwrap();
        assert_eq!(bound_chat["X-Device-Id"], "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee");
        assert_eq!(bound_chat["X-Channel-Device-Id"], "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee");
        assert_eq!(bound_chat["X-Device-Name"], "linux-aaaaaaaa");
        assert_eq!(bound_chat["X-Machine-Id"], "11223344556677889900aabbccddeeff");
        let bound_refresh = refresh_with(&bound_cli, &mut || store.next_id()).unwrap();
        assert_eq!(bound_refresh["X-Device-Id"], "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee");
        assert_eq!(bound_refresh["X-Machine-Id"], "11223344556677889900aabbccddeeff");
        let bound_bill = billing_with(&bound_cli, true, &mut || store.next_id()).unwrap();
        assert_eq!(bound_bill["X-Device-Id"], "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee");
        assert_eq!(bound_bill["X-Machine-Id"], "11223344556677889900aabbccddeeff");
    }

    #[test]
    fn sticky_conversation_with_and_without_caller_and_distinct_conversations() {
        let store = MockStore::new(1_000_000);
        let secret = cn_secret(None);
        let caller_a = "a".repeat(64);
        let caller_b = "b".repeat(64);

        let turn1 = json!({ "messages": [{ "role": "user", "content": "hello" }] });
        let turn2 = json!({
            "messages": [
                { "role": "user", "content": "hello" },
                { "role": "assistant", "content": "hi" },
                { "role": "user", "content": "follow up" }
            ]
        });

        // 1. 新宿主带 workbuddyCaller：跨轮保持 X-Conversation-ID，新用户轮旋转 Request/Root ID
        let p_a = json!({ "workbuddyCaller": caller_a, "session": "ses-1" });
        let h1 = store.headers(&secret, &p_a, &turn1).unwrap();
        let h2 = store.headers(&secret, &p_a, &turn2).unwrap();
        assert_eq!(h1["X-Conversation-ID"], h2["X-Conversation-ID"]);
        assert_ne!(h1["X-Conversation-Request-ID"], h2["X-Conversation-Request-ID"]);
        assert_eq!(h2["X-Conversation-Request-ID"], h2["X-Root-Request-ID"]);
        assert_eq!(h1["X-Domain"], "www.workbuddy.cn");

        // 不同 caller 彼此隔离
        let p_b = json!({ "workbuddyCaller": caller_b, "session": "ses-1" });
        let h_b = store.headers(&secret, &p_b, &turn1).unwrap();
        assert_ne!(h1["X-Conversation-ID"], h_b["X-Conversation-ID"]);

        // 2. 旧宿主缺少 workbuddyCaller（向后兼容）：仍按 session 或首条 user 消息保持粘性
        let p_legacy = json!({});
        let hl1 = store.headers(&secret, &p_legacy, &turn1).unwrap();
        let hl2 = store.headers(&secret, &p_legacy, &turn2).unwrap();
        assert_eq!(hl1["X-Conversation-ID"], hl2["X-Conversation-ID"]);
        assert_ne!(hl1["X-Conversation-Request-ID"], hl2["X-Conversation-Request-ID"]);
        assert_ne!(hl1["X-Conversation-ID"], h1["X-Conversation-ID"]);

        // 另一段对话（不同首条 user 消息）拿到不同的 X-Conversation-ID
        let other_conv = json!({ "messages": [{ "role": "user", "content": "another topic" }] });
        let hl_other = store.headers(&secret, &p_legacy, &other_conv).unwrap();
        assert_ne!(hl1["X-Conversation-ID"], hl_other["X-Conversation-ID"]);

        // 显式 session 优先于首条 user 消息（长对话压缩丢弃首条后仍粘性）
        let p_ses = json!({ "session": "ses-compact" });
        let hs1 = store.headers(&secret, &p_ses, &turn1).unwrap();
        let hs2 = store.headers(&secret, &p_ses, &other_conv).unwrap();
        assert_eq!(hs1["X-Conversation-ID"], hs2["X-Conversation-ID"]);
    }

    #[test]
    fn tool_continuation_keeps_turn_ids_while_new_user_turn_rotates_them() {
        let store = MockStore::new(2_000_000);
        let secret = cn_secret(None);
        let params = json!({ "workbuddyCaller": "c".repeat(64) });

        let user_turn_1 = json!({
            "messages": [
                { "role": "system", "content": "sys" },
                { "role": "user", "content": "run ls" }
            ]
        });
        let tool_cont_1 = json!({
            "messages": [
                { "role": "system", "content": "sys" },
                { "role": "user", "content": "run ls" },
                { "role": "assistant", "content": null, "tool_calls": [{ "id": "call_1" }] },
                { "role": "tool", "tool_call_id": "call_1", "content": "file.txt" }
            ]
        });
        let user_turn_2 = json!({
            "messages": [
                { "role": "system", "content": "sys" },
                { "role": "user", "content": "run ls" },
                { "role": "assistant", "content": "done" },
                { "role": "user", "content": "now read file.txt" }
            ]
        });

        let h1 = store.headers(&secret, &params, &user_turn_1).unwrap();
        let h_cont = store.headers(&secret, &params, &tool_cont_1).unwrap();
        let h2 = store.headers(&secret, &params, &user_turn_2).unwrap();

        assert_eq!(h1["X-Conversation-ID"], h_cont["X-Conversation-ID"]);
        assert_eq!(h1["X-Conversation-Request-ID"], h_cont["X-Conversation-Request-ID"]);
        assert_eq!(h1["X-Root-Request-ID"], h_cont["X-Root-Request-ID"]);
        assert_ne!(h1["X-Conversation-Message-ID"], h_cont["X-Conversation-Message-ID"]);

        assert_eq!(h1["X-Conversation-ID"], h2["X-Conversation-ID"]);
        assert_ne!(h1["X-Conversation-Request-ID"], h2["X-Conversation-Request-ID"]);
        assert_ne!(h1["X-Root-Request-ID"], h2["X-Root-Request-ID"]);
        assert_eq!(h2["X-Conversation-Request-ID"], h2["X-Root-Request-ID"]);
    }

    #[test]
    fn tracking_key_matches_json_serialization_and_handles_cas_and_ttl_safely() {
        let authority = account::authority(&cn_secret(None));
        let first = json!({ "role": "user", "content": "hi" });
        let streamed = tracking_key("abc", &authority, None, Some(&first)).unwrap();
        let direct = util::hash(
            &json!({ "caller": "abc", "authority": authority, "session": Value::Null, "first": first })
                .to_string(),
        );
        assert_eq!(streamed, direct);

        let store = MockStore::new(10_000);
        // 首次写入 + 1 小时内复用不重复写
        let s1 = store.resolve("k1").unwrap();
        assert_eq!(store.writes.get(), 1);
        store.now.set(10_000 + 60_000);
        assert_eq!(store.resolve("k1").unwrap(), s1);
        assert_eq!(store.writes.get(), 1);

        // 超过 1 小时触发时间续期写入
        store.now.set(10_000 + TRACKING_TOUCH_MS + 1);
        assert_eq!(store.resolve("k1").unwrap(), s1);
        assert_eq!(store.writes.get(), 2);

        // 超过 7 天过期清理并分配新盐
        store.now.set(10_000 + TRACKING_TOUCH_MS + 1 + TRACKING_TTL_MS);
        let s2 = store.resolve("k1").unwrap();
        assert_ne!(s1, s2);

        // 偶发 CAS 冲突重试成功；持续冲突与不兼容版本均安全返回 409
        store.fail_cas_times.set(2);
        assert!(store.resolve("k2").is_ok());

        store.fail_cas_times.set(10);
        assert_eq!(store.resolve("k3").unwrap_err().status, Some(409));

        store.fail_cas_times.set(0);
        store.compatible.set(false);
        assert_eq!(store.resolve("k1").unwrap_err().status, Some(409));
    }
}
