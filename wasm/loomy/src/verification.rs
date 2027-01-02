//! Loomy 每日签到极验 v4（geetest4）安全验证；由宿主租约约束，轮询/回传只读临时状态且不联网。

use agent2api_wasm_sdk::{self as sdk, json, state, verification as lease, Error, Result, Value};
use sha2::{Digest, Sha256};

const PROVIDER: &str = "loomy";
const CONVERSATION: &str = "loomy-daily-claim";
const KEY: &str = "claim-verification";
const CLIENT_TTL: i64 = 40_000;
const VERIFY_TTL: i64 = 50_000;
const REPLAY_TTL: i64 = 120_000;
const MANUAL_CLIENT_WAIT_MS: i64 = 12_000;
const MIN_TAIL_MS: i64 = 25_000;
const PROOF_FIELDS: [&str; 4] = ["lot_number", "captcha_output", "pass_token", "gen_time"];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Geetest4Proof {
    pub lot_number: String,
    pub captcha_output: String,
    pub pass_token: String,
    pub gen_time: String,
}

fn changed() -> Error {
    Error::http(409, "Loomy 账号或凭据已变化，请重新签到")
}

fn text<'a>(value: &'a Value, key: &str) -> &'a str {
    value[key].as_str().unwrap_or("")
}

fn hash_hex(input: &str) -> String {
    Sha256::digest(input.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn bound(payload: &Value, record: &Value) -> Result<()> {
    if payload["provider"] != PROVIDER || payload["accountId"] != record["id"] {
        return Err(Error::http(400, "领取验证必须明确绑定当前账号与提供商"));
    }
    Ok(())
}

/// 与宿主 `valid_geetest4_config` 一致：非空、长度不超过 128、仅含 ASCII 字母数字及 `-`/`_`。
pub fn valid_captcha_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

/// 解析并严格校验宿主回传的 geetest4 验证凭据 JSON 字符串。
pub fn parse_geetest4_proof(param: &str) -> Result<Geetest4Proof> {
    let invalid = || Error::http(428, "请为当前账号重新完成每日签到安全验证");
    if param.trim().is_empty() || param.len() > 16_384 || param.contains(['\r', '\n', '\0']) {
        return Err(invalid());
    }
    let parsed: Value = serde_json::from_str(param).map_err(|_| invalid())?;
    let object = parsed.as_object().ok_or_else(invalid)?;
    if object.len() != PROOF_FIELDS.len() {
        return Err(invalid());
    }
    let read_field = |key: &str| -> Result<String> {
        let value = object
            .get(key)
            .and_then(Value::as_str)
            .filter(|text| {
                !text.is_empty() && text.len() <= 8192 && !text.chars().any(char::is_control)
            })
            .ok_or_else(invalid)?;
        Ok(value.to_string())
    };
    Ok(Geetest4Proof {
        lot_number: read_field("lot_number")?,
        captcha_output: read_field("captcha_output")?,
        pass_token: read_field("pass_token")?,
        gen_time: read_field("gen_time")?,
    })
}

fn binding_of(record: &Value) -> String {
    hash_hex(&json!([record["id"], record["secret"]]).to_string())
}

fn config_of(record: &Value, binding: &str, captcha_id: &str) -> Value {
    let config_id = hash_hex(
        &json!([PROVIDER, record["id"], binding, "geetest4", captcha_id]).to_string(),
    )[..32]
        .to_string();
    json!({
        "enabled": true,
        "engine": "geetest4",
        "provider": PROVIDER,
        "accountId": record["id"],
        "configId": config_id,
        "captchaId": captcha_id
    })
}

fn consume(state: &mut Value, param: &str, now: i64) -> Result<()> {
    // 宿主事务校验要求 32 位十六进制摘要（SHA-256 前 32 个字符）。
    let hash = hash_hex(param)[..32].to_string();
    let used = state["consumed"]
        .as_array_mut()
        .ok_or_else(|| Error::new("领取验证状态异常"))?;
    if used.iter().any(|item| item["hash"] == hash) {
        return Err(Error::http(428, "这份验证码已经使用，请重新验证"));
    }
    if used.len() >= 128 {
        return Err(Error::http(429, "近期领取验证过多，请稍后重试"));
    }
    used.push(json!({ "hash": hash, "at": now }));
    Ok(())
}

fn change<T>(mut action: impl FnMut(&mut Value, i64) -> Result<T>) -> Result<T> {
    // 读取宿主原行（支持宿主注入维护标志的禁用账号签到轮询）。
    let record = sdk::account()?;
    let binding = binding_of(&record);
    for _ in 0..8 {
        let snapshot = state::conversation_get(CONVERSATION, KEY, 1)?;
        let mut value = snapshot.value.clone();
        if !snapshot.compatible || !value.is_object() || value["binding"] != binding {
            value = json!({ "binding": binding, "clients": {}, "request": null, "consumed": [] });
        }
        if !value["clients"].is_object() {
            value["clients"] = json!({});
        }
        if !value["consumed"].is_array() {
            value["consumed"] = json!([]);
        }
        let now = sdk::now();
        if let Some(clients) = value["clients"].as_object_mut() {
            clients.retain(|_, client| {
                client["seenAt"]
                    .as_i64()
                    .is_some_and(|at| at > 0 && at <= now && now.saturating_sub(at) < CLIENT_TTL)
            });
        }
        if let Some(used) = value["consumed"].as_array_mut() {
            used.retain(|item| {
                item["at"]
                    .as_i64()
                    .is_some_and(|at| at > 0 && at <= now && now.saturating_sub(at) < REPLAY_TTL)
            });
        }
        if value["request"].is_object() {
            let id = text(&value["request"], "requestId");
            if id.is_empty() || !lease::check(id)?.valid {
                value["request"] = Value::Null;
            }
        }
        let result = action(&mut value, now)?;
        if binding_of(&sdk::account()?) != binding {
            return Err(changed());
        }
        if state::conversation_compare_exchange(
            CONVERSATION,
            KEY,
            1,
            snapshot.revision,
            value,
            REPLAY_TTL,
        )? {
            return Ok(result);
        }
    }
    Err(Error::http(409, "领取验证状态正在变化，请重试"))
}

fn check_client_ready() -> Result<bool> {
    change(|state, _| {
        if state["request"].is_object() {
            return Err(Error::http(428, "当前账号已有领取等待验证"));
        }
        Ok(state["clients"]
            .as_object()
            .into_iter()
            .flat_map(|clients| clients.values())
            .any(|client| client["ready"] == true))
    })
}

enum WaitOutcome {
    Pending,
    NoClient,
    Replied(Value),
}

/// 发起一次宿主租约约束的 geetest4 验证并等待前端回传凭据；调用时不得持有账号锁。
pub fn prepare(
    plan_id: &str,
    plan_name: &str,
    captcha_id: &str,
    manual: bool,
    deadline: i64,
) -> Result<Geetest4Proof> {
    if !valid_captcha_id(captcha_id) {
        return Err(Error::http(
            428,
            "上游返回的安全验证配置无效，请在 Loomy 官方客户端内手动领取",
        ));
    }
    let record = sdk::account()?;
    let binding = binding_of(&record);
    let config = config_of(&record, &binding, captcha_id);
    // 先初始化会话状态槽（确保 binding 已落槽，满足宿主发布租约时的前置校验）。
    let ready = check_client_ready()?;
    if !ready && !manual {
        return Err(Error::http(
            428,
            "今日签到需要安全验证，请打开管理面板手动签到或在 Loomy 官方客户端内领取",
        ));
    }
    let budget = deadline
        .saturating_sub(sdk::now())
        .saturating_sub(MIN_TAIL_MS)
        .min(VERIFY_TTL);
    if budget < 5_000 {
        return Err(Error::http(428, "本轮剩余时间不足以完成验证，请重新签到"));
    }
    let mut wait = lease::open(
        plan_id,
        text(&config, "configId"),
        budget as u64,
        lease::StateSlot {
            conversation: CONVERSATION,
            key: KEY,
            schema: 1,
        },
    )?;
    let request_id = wait.request_id().to_string();
    change(|state, _| {
        if state["request"].is_object() {
            return Err(Error::http(428, "当前账号已有领取等待验证"));
        }
        state["request"] = json!({
            "requestId": request_id,
            "provider": PROVIDER,
            "accountId": record["id"],
            "planId": plan_id,
            "planName": plan_name,
            "configId": config["configId"],
            "config": config,
            "expiresAt": wait.expires_at(),
            "clientId": null,
            "reply": null
        });
        Ok(())
    })?;
    let unclaimed_deadline = sdk::now().saturating_add(MANUAL_CLIENT_WAIT_MS);
    loop {
        if binding_of(&sdk::account()?) != binding {
            return Err(changed());
        }
        let outcome = change(|state, now| {
            let request = &state["request"];
            if request["requestId"] != request_id {
                return Err(Error::http(428, "每日签到安全验证已取消或过期，请重新签到"));
            }
            if request["reply"].is_object() {
                let reply = request["reply"].clone();
                state["request"] = Value::Null;
                return Ok(WaitOutcome::Replied(reply));
            }
            if !ready && request["clientId"].is_null() && now >= unclaimed_deadline {
                state["request"] = Value::Null;
                return Ok(WaitOutcome::NoClient);
            }
            Ok(WaitOutcome::Pending)
        })?;
        match outcome {
            WaitOutcome::Pending => {}
            WaitOutcome::NoClient => {
                let _ = wait.close();
                return Err(Error::http(
                    428,
                    "没有可用的验证码界面，请保持管理面板在前台后重试，或在 Loomy 官方客户端内领取",
                ));
            }
            WaitOutcome::Replied(reply) => {
                wait.close()?;
                let status = text(&reply, "status");
                if status != "verified" {
                    let message = match status {
                        "cancelled" => "已取消每日签到安全验证",
                        "timeout" => "每日签到安全验证超时，请重新签到",
                        _ => "每日签到安全验证未通过，请重新签到",
                    };
                    return Err(Error::http(428, message));
                }
                return parse_geetest4_proof(text(&reply, "param"));
            }
        }
        sdk::sleep(300)?;
    }
}

pub fn poll(payload: &Value) -> Result<Value> {
    let record = sdk::account()?;
    bound(payload, &record)?;
    let client = text(payload, "clientId");
    if client.trim().is_empty() || client.len() > 128 || client.chars().any(char::is_control) {
        return Err(Error::http(400, "验证界面标识无效"));
    }
    change(|state, now| {
        let clients = state["clients"]
            .as_object_mut()
            .ok_or_else(|| Error::new("领取验证状态异常"))?;
        if !clients.contains_key(client) && clients.len() >= 32 {
            return Err(Error::http(429, "验证界面过多，请关闭多余面板"));
        }
        clients.insert(
            client.to_string(),
            json!({ "ready": payload["ready"] == true, "seenAt": now }),
        );
        let request = &mut state["request"];
        let owned = request.is_object() && request["clientId"] == client;
        let select = owned
            || request.is_object() && request["clientId"].is_null() && payload["ready"] == true;
        let task = if select && request["accountId"] == record["id"] && request["reply"].is_null() {
            request["clientId"] = json!(client);
            json!({
                "requestId": request["requestId"],
                "provider": PROVIDER,
                "accountId": record["id"],
                "planId": request["planId"],
                "planName": request["planName"],
                "expiresAt": request["expiresAt"],
                "remainingMs": request["expiresAt"].as_i64().unwrap_or(0).saturating_sub(now),
                "config": request["config"]
            })
        } else {
            Value::Null
        };
        Ok(json!({ "supported": true, "pollMs": 5000, "active": !task.is_null(), "task": task }))
    })
}

pub fn complete(payload: &Value) -> Result<Value> {
    let record = sdk::account()?;
    bound(payload, &record)?;
    change(|state, now| {
        let request = &state["request"];
        if !request.is_object() || request["requestId"] != payload["requestId"] {
            return Ok(json!({ "accepted": false, "reason": "expired" }));
        }
        if request["clientId"].as_str().is_none()
            || request["clientId"] != payload["clientId"]
            || request["planId"] != payload["planId"]
            || request["accountId"] != record["id"]
            || request["configId"] != payload["configId"]
        {
            return Err(Error::http(400, "验证结果与当前账号、配置或界面不匹配"));
        }
        if request["reply"].is_object() {
            return Ok(json!({ "accepted": false, "reason": "already_submitted" }));
        }
        let status = text(payload, "status");
        if !["verified", "cancelled", "timeout", "failed"].contains(&status) {
            return Err(Error::http(400, "领取验证结果状态无效"));
        }
        let param = if status == "verified" {
            text(payload, "param")
        } else {
            ""
        };
        if status == "verified" {
            parse_geetest4_proof(param)?;
            consume(state, param, now)?;
        }
        state["request"]["reply"] = json!({ "status": status, "param": param });
        Ok(json!({ "accepted": true }))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_captcha_id_matching_host_rules() {
        assert!(valid_captcha_id("e413ccd653dcac337756536bc4d32413"));
        assert!(valid_captcha_id("gt4_id-123"));
        assert!(valid_captcha_id(&"a".repeat(128)));

        assert!(!valid_captcha_id(""));
        assert!(!valid_captcha_id(&"a".repeat(129)));
        assert!(!valid_captcha_id("id with space"));
        assert!(!valid_captcha_id("id/slash"));
        assert!(!valid_captcha_id("id\nline"));
    }

    #[test]
    fn config_of_emits_exact_six_geetest4_fields_and_32_hex_config_id() {
        let record = json!({ "id": "acc-1", "secret": { "session": "sess-1" } });
        let binding = binding_of(&record);
        assert_eq!(binding.len(), 64);
        assert!(binding.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()));

        let config = config_of(&record, &binding, "e413ccd653dcac337756536bc4d32413");
        let object = config.as_object().unwrap();
        assert_eq!(object.len(), 6);
        let mut keys: Vec<&str> = object.keys().map(String::as_str).collect();
        keys.sort();
        assert_eq!(
            keys,
            vec!["accountId", "captchaId", "configId", "enabled", "engine", "provider"]
        );
        assert_eq!(config["enabled"], true);
        assert_eq!(config["engine"], "geetest4");
        assert_eq!(config["provider"], "loomy");
        assert_eq!(config["accountId"], "acc-1");
        assert_eq!(config["captchaId"], "e413ccd653dcac337756536bc4d32413");
        assert!(config.get("riskType").is_none());

        let config_id = config["configId"].as_str().unwrap();
        assert_eq!(config_id.len(), 32);
        assert!(config_id
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()));
    }

    #[test]
    fn parse_geetest4_proof_accepts_valid_and_rejects_malformed() {
        let valid = r#"{"lot_number":"lot-1","captcha_output":"out-2","pass_token":"tok-3","gen_time":"1798890000"}"#;
        let proof = parse_geetest4_proof(valid).unwrap();
        assert_eq!(
            proof,
            Geetest4Proof {
                lot_number: "lot-1".into(),
                captcha_output: "out-2".into(),
                pass_token: "tok-3".into(),
                gen_time: "1798890000".into(),
            }
        );

        let too_long_field = format!(
            r#"{{"lot_number":"{}","captcha_output":"2","pass_token":"3","gen_time":"4"}}"#,
            "a".repeat(8193)
        );
        let invalid_cases = [
            "",
            "   ",
            "not-json",
            "[]",
            "{\"lot_number\":\"1\",\"captcha_output\":\"2\",\"pass_token\":\"3\"}",
            "{\"lot_number\":\"1\",\"captcha_output\":\"2\",\"pass_token\":\"3\",\"gen_time\":\"4\",\"extra\":\"5\"}",
            "{\"lot_number\":\"\",\"captcha_output\":\"2\",\"pass_token\":\"3\",\"gen_time\":\"4\"}",
            "{\"lot_number\":\"1\",\"captcha_output\":2,\"pass_token\":\"3\",\"gen_time\":\"4\"}",
            "{\"lot_number\":\"1\\n\",\"captcha_output\":\"2\",\"pass_token\":\"3\",\"gen_time\":\"4\"}",
            "{\"lot_number\":\"1\",\"captcha_output\":\"2\",\"pass_token\":\"3\",\"gen_time\":\"4\"}\n",
            "{\"lot_number\":\"1\",\"captcha_output\":\"2\",\"pass_token\":\"3\",\"gen_time\":\"4\"}\0",
            too_long_field.as_str(),
        ];
        for raw in invalid_cases {
            let err = parse_geetest4_proof(raw).unwrap_err();
            assert_eq!(err.status, Some(428), "case should return 428: {raw:?}");
        }
    }
}
