//! 每日积分领取人机验证；由宿主租约约束，轮询/回传只读临时状态且不联网。
//! 参数来自官方办公页阿里云验证码 V2 配置（prefix=hk1r5l, sceneId=1pkmy0x3, region=cn）。

use super::{account, util};
use agent2api_wasm_sdk::{self as sdk, json, state, verification as lease, Error, Result, Value};

const PROVIDER: &str = "raccoon";
const CONVERSATION: &str = "raccoon-daily-claim";
const KEY: &str = "claim-verification";
const CLIENT_TTL: i64 = 40_000;
const VERIFY_TTL: i64 = 50_000;
const REPLAY_TTL: i64 = 120_000;
const MANUAL_CLIENT_WAIT_MS: i64 = 12_000;

const CAPTCHA_PREFIX: &str = "hk1r5l";
const CAPTCHA_SCENE_ID: &str = "1pkmy0x3";
const CAPTCHA_REGION: &str = "cn";
const CAPTCHA_PROTOCOL: &str = "v2";

fn changed() -> Error {
    Error::http(409, "小浣熊账号或凭据已变化，请重新签到")
}

fn text<'a>(value: &'a Value, key: &str) -> &'a str {
    value[key].as_str().unwrap_or("")
}

fn bound(payload: &Value, record: &Value) -> Result<()> {
    if payload["provider"] != PROVIDER || payload["accountId"] != record["id"] {
        return Err(Error::http(400, "领取验证必须明确绑定当前账号与提供商"));
    }
    Ok(())
}

fn proof(value: &str) -> Result<()> {
    if value.trim().is_empty() || value.len() > 16_384 || value.contains(['\r', '\n', '\0']) {
        return Err(Error::http(428, "请为当前账号重新完成每日积分人机验证"));
    }
    Ok(())
}

fn binding_of(record: &Value) -> String {
    util::hash(&json!([record["id"], record["secret"]]).to_string())
}

fn config_of(record: &Value, binding: &str) -> Value {
    let config_id = util::hash(
        &json!([
            PROVIDER,
            record["id"],
            binding,
            CAPTCHA_PREFIX,
            CAPTCHA_SCENE_ID,
            CAPTCHA_REGION,
            CAPTCHA_PROTOCOL
        ])
        .to_string(),
    );
    let config_id = config_id[..32].to_string();
    json!({
        "enabled": true,
        "engine": "aliyun",
        "provider": PROVIDER,
        "accountId": record["id"],
        "configId": config_id,
        "prefix": CAPTCHA_PREFIX,
        "sceneId": CAPTCHA_SCENE_ID,
        "region": CAPTCHA_REGION,
        "skipModelRequest": false,
        "protocol": CAPTCHA_PROTOCOL
    })
}

fn consume(state: &mut Value, param: &str, now: i64) -> Result<()> {
    // 宿主事务校验要求 32 位十六进制摘要（SHA-256 前 32 个字符）。
    let hash = util::hash(param)[..32].to_string();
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
    let record = account::record()?;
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
        if binding_of(&account::record()?) != binding {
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

/// 发起一次宿主租约约束的人机验证并等待前端回传 captcha_param；调用时不得持有账号锁。
pub fn prepare(plan_id: &str, plan_name: &str, manual: bool, deadline: i64) -> Result<String> {
    let record = account::record()?;
    let binding = binding_of(&record);
    let config = config_of(&record, &binding);
    // 先检查并初始化会话槽（保证 binding 已写入状态槽，满足宿主租约发布时的前置校验）。
    let ready = check_client_ready()?;
    if !ready && !manual {
        return Err(Error::http(
            428,
            "小浣熊每日积分需要人机验证，请打开管理面板手动签到或前往小浣熊网页/客户端领取",
        ));
    }
    let budget = deadline
        .saturating_sub(sdk::now())
        .saturating_sub(25_000)
        .min(VERIFY_TTL);
    if budget < 5_000 {
        return Err(Error::http(428, "本轮剩余时间不足以完成验证，请重新签到"));
    }
    // 手动签到（含批量「全部签到」）直接开启租约并发布等待请求，由宿主通知前端精准定位当前账号，
    // 避免多账号批量签到时前端盲轮询错过等待窗口。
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
        if binding_of(&account::record()?) != binding {
            return Err(changed());
        }
        let outcome = change(|state, now| {
            let request = &state["request"];
            if request["requestId"] != request_id {
                return Err(Error::http(428, "每日积分人机验证已取消或过期，请重新签到"));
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
                    "没有可用的验证码界面，请保持管理面板在前台后重试，或前往小浣熊网页/客户端领取",
                ));
            }
            WaitOutcome::Replied(reply) => {
                wait.close()?;
                let status = text(&reply, "status");
                if status != "verified" {
                    let message = match status {
                        "cancelled" => "已取消每日积分人机验证",
                        "timeout" => "每日积分人机验证超时，请重新签到",
                        _ => "每日积分人机验证未通过，请重新签到",
                    };
                    return Err(Error::http(428, message));
                }
                let param = text(&reply, "param").to_string();
                proof(&param)?;
                return Ok(param);
            }
        }
        sdk::sleep(300)?;
    }
}

pub fn poll(payload: &Value) -> Result<Value> {
    let record = account::record()?;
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
        let select =
            owned || request.is_object() && request["clientId"].is_null() && payload["ready"] == true;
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
    let record = account::record()?;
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
            proof(param)?;
            consume(state, param, now)?;
        }
        state["request"]["reply"] = json!({ "status": status, "param": param });
        Ok(json!({ "accepted": true }))
    })
}
