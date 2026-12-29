//! 沿用 Loomy 会话与消息追踪字段；鉴权取自账号，来源与用途由插件决定。

use agent2api_wasm_sdk::{json, Result, Value};
use sha2::{Digest, Sha256};

use super::{sign, CLIENT_IDENTITY, KERNEL_IDENTITY};

fn header(headers: &Value, name: &str) -> Option<String> {
    let value = headers
        .as_object()?
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))?
        .1
        .as_str()?
        .trim();
    (!value.is_empty()
        && value.len() <= 256
        && value.is_ascii()
        && !value.bytes().any(|byte| byte.is_ascii_control()))
    .then(|| value.to_string())
}

fn valid_traceparent(value: &str) -> bool {
    let parts: Vec<&str> = value.split('-').collect();
    let hex = |value: &str, length: usize| {
        value.len() == length && value.bytes().all(|byte| byte.is_ascii_hexdigit())
    };
    parts.len() == 4
        && parts[0] == "00"
        && hex(parts[1], 32)
        && hex(parts[2], 16)
        && hex(parts[3], 2)
        && parts[1].bytes().any(|byte| byte != b'0')
        && parts[2].bytes().any(|byte| byte != b'0')
}

fn session_digest(value: &str) -> String {
    format!("{:x}", Sha256::digest(value.as_bytes()))
}

fn session_ids(
    incoming: &Value,
    gateway_session: &str,
    new_uuid: impl FnOnce() -> Result<String>,
) -> Result<(String, String)> {
    let affinity = header(incoming, "x-session-affinity");
    let (chat_id, affinity) = if let Some(chat_id) = header(incoming, "chatid") {
        (chat_id, affinity)
    } else {
        // 宿主已按线程头和请求体排过优先级；旧宿主没有给会话号才从入站头兜底。
        let key = gateway_session.trim();
        let key = (!key.is_empty() && key.len() <= 1024 && !key.contains('\0'))
            .then(|| key.to_string())
            .or_else(|| header(incoming, "x-opencode-session"))
            .or_else(|| header(incoming, "x-session-id"))
            .or_else(|| affinity.clone());
        match key {
            Some(key) => {
                let digest = session_digest(&key);
                let chat_id = format!(
                    "chat-{}-{}-{}-{}-{}",
                    &digest[..8],
                    &digest[8..12],
                    &digest[12..16],
                    &digest[16..20],
                    &digest[20..32]
                );
                // 低优先级的亲和标识若指向另一会话，也不能用它给这个 ChatId 选路。
                (chat_id, affinity.filter(|value| value == &key))
            }
            None => (format!("chat-{}", new_uuid()?), None),
        }
    };
    let affinity = affinity.unwrap_or_else(|| format!("ses_{}", &session_digest(&chat_id)[..24]));
    Ok((chat_id, affinity))
}

pub fn device_id(account_key: &str) -> Option<String> {
    let trimmed = account_key.trim();
    if trimmed.is_empty() {
        return None;
    }
    let digest = Sha256::digest(format!("loomy-device:{trimmed}").as_bytes());
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let hex: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    Some(format!(
        "desktop-{}-{}-{}-{}-{}",
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..]
    ))
}

pub fn build(
    session: &str,
    incoming: &Value,
    image: bool,
    gateway_session: &str,
    account_key: &str,
) -> Result<Value> {
    let (chat_id, affinity) = session_ids(incoming, gateway_session, sign::uuid)?;
    let msg_id = match header(incoming, "msgid").or_else(|| header(incoming, "x-request-id")) {
        Some(value) => value,
        None => format!("msg-{}", sign::uuid()?),
    };
    let turn_id = header(incoming, "turnid").unwrap_or_else(|| msg_id.clone());
    let traceparent = match header(incoming, "traceparent").filter(|value| valid_traceparent(value))
    {
        Some(value) => value.to_ascii_lowercase(),
        None => format!("00-{}-{}-01", sign::random_hex(16)?, sign::random_hex(8)?),
    };
    let mut headers = json!({
        "Content-Type": "application/json;charset=utf-8", "token": session, "Authorization": format!("Bearer {session}"),
        "traceparent": traceparent, "ChatId": chat_id, "MsgId": msg_id, "TurnId": turn_id,
        "x-session-affinity": affinity,
        "InvokeOrigin": "user",
        "X-Loomy-Client": CLIENT_IDENTITY,
        "X-Loomy-Request-Purpose": if image { "image_generate" } else { "chat.message" },
        "Accept": if image { "application/json" } else { "text/event-stream" }
    });
    if let Some(device) = device_id(account_key) {
        headers["X-Loomy-Device-ID"] = json!(device);
    }
    if !image {
        headers["X-Loomy-Kernel"] = json!(KERNEL_IDENTITY);
    }
    Ok(headers)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn incoming() -> Value {
        json!({"MsgId": "msg-test", "traceparent": "00-0123456789abcdef0123456789abcdef-0123456789abcdef-01"})
    }

    #[test]
    fn conversation_and_affinity_survive_message_changes() {
        let first = build("test-session", &incoming(), false, "conversation-1", "loomy-1").unwrap();
        let mut next = incoming();
        next["MsgId"] = json!("msg-next");
        let next = build("test-session", &next, false, "conversation-1", "loomy-1").unwrap();
        assert_eq!(first["ChatId"], next["ChatId"]);
        assert_eq!(first["x-session-affinity"], next["x-session-affinity"]);
        assert_ne!(first["MsgId"], next["MsgId"]);
        assert_eq!(next["TurnId"], "msg-next");
        assert!(first["ChatId"].as_str().unwrap().starts_with("chat-"));
        assert!(first["x-session-affinity"]
            .as_str()
            .unwrap()
            .starts_with("ses_"));
        let other = build("test-session", &incoming(), false, "conversation-2", "loomy-1").unwrap();
        assert_ne!(first["ChatId"], other["ChatId"]);
        assert_ne!(first["x-session-affinity"], other["x-session-affinity"]);
    }

    #[test]
    fn preserves_official_tracking_but_not_client_auth_or_purpose() {
        let mut input = incoming();
        input["cHaTiD"] = json!("chat-parent");
        input["TurnId"] = json!("msg-parent");
        input["X-Session-Affinity"] = json!("ses_official");
        input["InvokeOrigin"] = json!("system");
        input["X-Loomy-Request-Purpose"] = json!("chat.title");
        input["Authorization"] = json!("Bearer downstream-key");
        input["token"] = json!("downstream-key");
        for (image, purpose) in [(false, "chat.message"), (true, "image_generate")] {
            let headers = build("test-session", &input, image, "gateway-thread", "loomy-1").unwrap();
            assert_eq!(headers["ChatId"], "chat-parent");
            assert_eq!(headers["TurnId"], "msg-parent");
            assert_eq!(headers["x-session-affinity"], "ses_official");
            assert_eq!(headers["InvokeOrigin"], "user");
            assert_eq!(headers["X-Loomy-Request-Purpose"], purpose);
            assert_eq!(headers["Authorization"], "Bearer test-session");
            assert_eq!(headers["token"], "test-session");
        }
    }

    #[test]
    fn supports_opencode_and_affinity_only_clients() {
        for name in ["x-opencode-session", "x-session-id", "x-session-affinity"] {
            let mut input = incoming();
            input[name] = json!("ses_client");
            let first = build("test-session", &input, false, "", "loomy-1").unwrap();
            let next = build("test-session", &input, false, "ses_client", "loomy-1").unwrap();
            assert_eq!(first["ChatId"], next["ChatId"]);
            assert_eq!(first["x-session-affinity"], next["x-session-affinity"]);
            if name == "x-session-affinity" {
                assert_eq!(next["x-session-affinity"], "ses_client");
            }
        }
    }

    #[test]
    fn invalid_tracking_headers_use_defaults() {
        let mut input = incoming();
        input["ChatId"] = json!("chat-test");
        input["TurnId"] = json!("bad\r\nheader");
        input["X-Session-Affinity"] = json!("bad\nheader");
        let headers = build("test-session", &input, false, "", "loomy-1").unwrap();
        assert_eq!(headers["TurnId"], "msg-test");
        assert!(headers["x-session-affinity"]
            .as_str()
            .unwrap()
            .starts_with("ses_"));
    }

    #[test]
    fn missing_session_generates_fresh_tracking_for_each_request() {
        let input = incoming();
        let ids = |uuid: &str| session_ids(&input, "", || Ok(uuid.to_string())).unwrap();
        let (first, first_affinity) = ids("00000000-0000-4000-8000-000000000001");
        let (next, next_affinity) = ids("00000000-0000-4000-8000-000000000002");
        assert_eq!(first, "chat-00000000-0000-4000-8000-000000000001");
        assert_eq!(next, "chat-00000000-0000-4000-8000-000000000002");
        assert_ne!(first_affinity, next_affinity);
    }

    #[test]
    fn gateway_session_wins_over_conflicting_client_identifiers() {
        let expected = build("test-session", &incoming(), false, "gateway-thread", "loomy-1").unwrap();
        let mut input = incoming();
        input["ah-thread-id"] = json!("gateway-thread");
        for alternative in ["client-a", "client-b"] {
            for name in ["x-opencode-session", "x-session-id", "x-session-affinity"] {
                input[name] = json!(alternative);
            }
            let actual = build("test-session", &input, false, "gateway-thread", "loomy-1").unwrap();
            assert_eq!(actual["ChatId"], expected["ChatId"]);
            assert_eq!(actual["x-session-affinity"], expected["x-session-affinity"]);
        }
        input["ah-thread-id"] = json!("other-thread");
        let other = build("test-session", &input, false, "other-thread", "loomy-1").unwrap();
        assert_ne!(other["ChatId"], expected["ChatId"]);
        assert_ne!(other["x-session-affinity"], expected["x-session-affinity"]);
    }

    #[test]
    fn sends_v2_identity_without_legacy_version_or_risk_claims() {
        let chat = build("test-session", &incoming(), false, "thread-1", "loomy-123").unwrap();
        assert_eq!(chat["X-Loomy-Client"], CLIENT_IDENTITY);
        assert_eq!(chat["X-Loomy-Kernel"], KERNEL_IDENTITY);
        assert_eq!(chat["X-Loomy-Device-ID"], device_id("loomy-123").unwrap());
        assert_eq!(chat["X-Loomy-Request-Purpose"], "chat.message");
        assert!(chat.get("loomy-version").is_none());
        assert!(chat.get("X-Loomy-Device-Token").is_none());
        assert!(chat.get("X-Loomy-Risk-Authorized").is_none());

        let image = build("test-session", &incoming(), true, "thread-1", "loomy-123").unwrap();
        assert_eq!(image["X-Loomy-Client"], CLIENT_IDENTITY);
        assert_eq!(image["X-Loomy-Device-ID"], device_id("loomy-123").unwrap());
        assert_eq!(image["X-Loomy-Request-Purpose"], "image_generate");
        assert!(image.get("X-Loomy-Kernel").is_none());
        assert!(image.get("loomy-version").is_none());
        assert!(image.get("X-Loomy-Device-Token").is_none());
        assert!(image.get("X-Loomy-Risk-Authorized").is_none());

        let no_device = build("test-session", &incoming(), false, "thread-1", "   ").unwrap();
        assert!(no_device.get("X-Loomy-Device-ID").is_none());
    }

    #[test]
    fn device_id_is_stable_per_account_and_v4_shaped() {
        assert_eq!(device_id(""), None);
        assert_eq!(device_id("   "), None);
        let one = device_id("loomy-1001").unwrap();
        let same = device_id(" loomy-1001 ").unwrap();
        let other = device_id("loomy-1002").unwrap();
        assert_eq!(one, same);
        assert_ne!(one, other);
        let uuid = one.strip_prefix("desktop-").unwrap();
        let parts: Vec<&str> = uuid.split('-').collect();
        assert_eq!(parts.len(), 5);
        assert_eq!(parts.iter().map(|p| p.len()).collect::<Vec<_>>(), vec![8, 4, 4, 4, 12]);
        assert!(parts[2].starts_with('4'));
        assert!(matches!(parts[3].as_bytes()[0], b'8' | b'9' | b'a' | b'b'));
        assert!(parts
            .iter()
            .all(|part| part.bytes().all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))));
    }
}
