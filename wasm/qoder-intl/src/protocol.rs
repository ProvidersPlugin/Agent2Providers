//! 国际 qodercli 固定信封；leading system 同步放入顶层 system 与 messages[0]，model_config 不带 thinking_config。
//! 会话编号按 provider + user + 种子（或开场指纹）生成稳定 UUID，避免泄露外部标识并维持多轮缓存前缀。
use super::{
    catalog, context, credentials::Credentials, endpoints, messages, reasoning, task_state, util,
};
use agent2api_wasm_sdk::{json, Error, Result, Value};
use sha2::{Digest, Sha256};

pub struct Payload {
    pub value: Value,
    pub thinking: bool,
    pub request_id: String,
    pub request_set_id: String,
    pub session_id: String,
    pub prompt_key: String,
}
pub fn build(
    body: &Value,
    model: &Value,
    credentials: &Credentials,
    session: Option<&str>,
    reuse: Option<(&str, &str)>,
) -> Result<Payload> {
    let key = model["upstreamKey"].as_str().unwrap_or("");
    let config = &model["config"];
    let normalized = messages::normalize(body)?;
    let messages = normalized.messages;
    let system = normalized.system;
    let tools = messages::tools(body)?;
    let thinking = reasoning::resolve(body, model);
    for field in ["max_tokens", "max_completion_tokens", "max_thinking_tokens"] {
        if body.get(field).is_some_and(|value| {
            !value.is_null()
                && value
                    .as_u64()
                    .is_none_or(|number| field != "max_thinking_tokens" && number == 0)
        }) {
            return Err(Error::http(400, format!("Qoder {field} 必须是有效整数")));
        }
    }
    if body
        .get("n")
        .is_some_and(|value| !value.is_null() && value.as_u64() != Some(1))
    {
        return Err(Error::http(400, "Qoder 当前对话通道每次只返回一条回答"));
    }
    if body
        .get("parallel_tool_calls")
        .is_some_and(|value| !value.is_null() && !value.is_boolean())
    {
        return Err(Error::http(400, "Qoder parallel_tool_calls 必须为布尔值"));
    }
    let limit = body["max_tokens"]
        .as_u64()
        .or_else(|| body["max_completion_tokens"].as_u64())
        .unwrap_or(catalog::MAX_OUTPUT as u64)
        .min(catalog::MAX_OUTPUT as u64) as i64;
    let request_id = util::uuid().unwrap_or_else(|_| fallback_request_id(&messages, limit));
    let chat_record_id = request_id.clone();
    let prompt_key = task_state::prompt_key(&messages);
    let now = util::now().unwrap_or(0);
    let (session, task) = match reuse {
        Some((set_id, sess_id)) => {
            let task = task_state::Task {
                id: set_id.to_string(),
                begin_at: now,
                answered: false,
            };
            (sess_id.to_string(), task)
        }
        None => {
            let seed = session
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .or_else(|| {
                    body["prompt_cache_key"]
                        .as_str()
                        .map(str::trim)
                        .filter(|value| !value.is_empty())
                })
                .or_else(|| {
                    body["session_id"]
                        .as_str()
                        .map(str::trim)
                        .filter(|value| !value.is_empty())
                })
                .or_else(|| {
                    body["user"]
                        .as_str()
                        .map(str::trim)
                        .filter(|value| !value.is_empty())
                });
            let session = session_id(&credentials.user, seed, &system, &messages)?;
            let task = task_state::resolve_at(&session, &prompt_key, now);
            (session, task)
        }
    };
    let record = task.id.clone();
    let last = messages
        .iter()
        .rev()
        .find(|row| row["role"] == "user")
        .map(|row| messages::text(&row["content"]))
        .unwrap_or_default();
    let mut parameters = json!({ "max_tokens": limit });
    for field in [
        "temperature",
        "top_p",
        "presence_penalty",
        "frequency_penalty",
        "stop",
        "seed",
        "logit_bias",
        "response_format",
        "max_thinking_tokens",
        "tool_choice",
        "n",
    ] {
        if let Some(value) = body.get(field).filter(|value| !value.is_null()) {
            parameters[field] = value.clone();
        }
    }
    if let Some(true) = thinking.enabled {
        parameters["enable_thinking"] = json!(true);
        if let Some(effort) = &thinking.effort {
            parameters["reasoning_effort"] = json!(effort);
        }
    }
    let mut slim = json!({ "key": key });
    for field in [
        "display_name",
        "model",
        "max_input_tokens",
        "is_reasoning",
        "is_vl",
        "source",
        "format",
    ] {
        if let Some(value) = config.get(field).filter(|value| !value.is_null()) {
            slim[field] = value.clone();
        }
    }
    let mut payload = json!({ "request_id": request_id, "request_set_id": record, "chat_record_id": chat_record_id,
        "session_id": session, "stream": true, "chat_task": "FREE_INPUT", "is_reply": true,
        "is_retry": false, "source": 1, "version": "3", "session_type": "qodercli", "agent_id": "agent_common",
        "task_id": "common", "code_language": "", "chat_prompt": "", "image_urls": null, "aliyun_user_type": "", "system": system,
        "messages": messages, "tools": tools, "parameters": parameters, "model_config": slim,
        "chat_context": { "chatPrompt": "", "imageUrls": null, "extra": { "context": [],
            "modelConfig": { "key": key, "is_reasoning": util::truthy(&config["is_reasoning"]) }, "originalContent": last },
            "features": [], "text": last },
        "business": { "product": "cli", "version": endpoints::COSY_VERSION, "type": "agent", "stage": task.stage(),
            "id": record, "name": last.chars().take(30).collect::<String>(), "begin_at": task.begin_at, "model_key": key } });
    if let Some(value) = body
        .get("parallel_tool_calls")
        .filter(|value| !value.is_null())
    {
        payload["parallel_tool_calls"] = value.clone();
    }
    context::apply(&mut payload, config, &messages, &tools, limit);
    Ok(Payload {
        value: payload,
        thinking: thinking.enabled.is_some() || thinking.effort.is_some(),
        request_id,
        request_set_id: record,
        session_id: session,
        prompt_key,
    })
}

fn fallback_request_id(messages: &[Value], limit: i64) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"qoder-req-fallback");
    hasher.update([0]);
    hasher.update(limit.to_string().as_bytes());
    hasher.update([0]);
    hasher.update(json!(messages).to_string().as_bytes());
    let digest = hasher.finalize();
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    task_state::format_uuid(bytes)
}

fn opening_fingerprint(system: &Value, messages: &[Value]) -> String {
    let sys_texts = system
        .as_array()
        .into_iter()
        .flatten()
        .map(messages::text)
        .collect::<Vec<_>>();
    let first_user = messages
        .iter()
        .find(|row| row["role"] == "user")
        .map(|row| task_state::strip_cache_control(&row["content"]))
        .unwrap_or(Value::Null);
    json!([sys_texts, first_user]).to_string()
}

fn session_id(
    user: &str,
    seed: Option<&str>,
    system: &Value,
    messages: &[Value],
) -> Result<String> {
    let resolved_seed = match seed {
        Some(value) if value.len() <= 1024 && !value.chars().any(char::is_control) => {
            value.to_string()
        }
        Some(_) => return Err(Error::http(400, "Qoder 会话标识过长或格式无效")),
        None => opening_fingerprint(system, messages),
    };
    let mut hasher = Sha256::new();
    hasher.update(b"qoder-session");
    hasher.update([0]);
    hasher.update(endpoints::PROVIDER.as_bytes());
    hasher.update([0]);
    hasher.update(user.as_bytes());
    hasher.update([0]);
    hasher.update(resolved_seed.as_bytes());
    let digest = hasher.finalize();
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    Ok(task_state::format_uuid(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_creds() -> Credentials {
        Credentials {
            access: "token".into(),
            refresh: "refresh".into(),
            expires: None,
            user: "user-1".into(),
            machine: "machine-1".into(),
            name: "n".into(),
            email: "e@example.com".into(),
        }
    }

    fn test_model() -> Value {
        json!({
            "upstreamKey": "ultimate",
            "reasoning": false,
            "config": {
                "key": "ultimate",
                "display_name": "Ultimate",
                "model": "",
                "max_input_tokens": 200000,
                "is_reasoning": false,
                "is_vl": true,
                "source": "system",
                "format": "openai",
                "thinking_config": { "enabled": true }
            }
        })
    }

    fn is_uuid(value: &str) -> bool {
        let parts: Vec<&str> = value.split('-').collect();
        let lens = [8, 4, 4, 4, 12];
        parts.len() == 5
            && parts.iter().zip(lens).all(|(part, len)| {
                part.len() == len
                    && part
                        .bytes()
                        .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
            })
    }

    #[test]
    fn session_id_is_stable_hashed_uuid_without_leaking_seed() {
        let creds = test_creds();
        let model = test_model();
        let turn1 = json!({
            "messages": [
                { "role": "system", "content": "You are Codex." },
                { "role": "user", "content": "review this diff" }
            ]
        });
        let turn2 = json!({
            "messages": [
                { "role": "system", "content": "You are Codex." },
                { "role": "user", "content": "review this diff" },
                { "role": "assistant", "content": "ok" },
                { "role": "user", "content": "check tests" }
            ]
        });
        let p1 = build(&turn1, &model, &creds, None, None).expect("build p1");
        let p2 = build(&turn2, &model, &creds, None, None).expect("build p2");
        assert!(is_uuid(&p1.session_id));
        assert_eq!(p1.session_id, p2.session_id);
        assert_eq!(p1.value["request_set_id"], p1.value["business"]["id"]);
        assert_eq!(p1.value["chat_record_id"], p1.value["request_id"]);
        assert_eq!(p1.value["business"]["version"], json!(endpoints::COSY_VERSION));
        assert_eq!(
            p1.value["system"],
            json!([{ "type": "text", "text": "You are Codex." }])
        );
        assert_eq!(p1.value["model_config"]["display_name"], json!("Ultimate"));
        assert_eq!(p1.value["model_config"]["model"], json!(""));
        assert_eq!(p1.value["model_config"]["max_input_tokens"], json!(200000));
        assert!(p1.value["model_config"].get("thinking_config").is_none());

        let other = json!({
            "messages": [
                { "role": "system", "content": "You are Codex." },
                { "role": "user", "content": "another task" }
            ]
        });
        let p_other = build(&other, &model, &creds, None, None).expect("build other");
        assert_ne!(p_other.session_id, p1.session_id);

        let seeded = json!({
            "prompt_cache_key": "019a-thread-secret",
            "messages": turn1["messages"]
        });
        let p_seed = build(&seeded, &model, &creds, None, None).expect("build seeded");
        assert!(is_uuid(&p_seed.session_id));
        assert_ne!(p_seed.session_id, p1.session_id);
        assert!(!p_seed.value.to_string().contains("019a-thread-secret"));

        // reuse 语义保留：排队重发沿用传入的 request_set_id 与 session_id
        let p_reuse = build(&turn1, &model, &creds, None, Some(("set-1", "sess-1")))
            .expect("build reuse");
        assert_eq!(p_reuse.request_set_id, "set-1");
        assert_eq!(p_reuse.session_id, "sess-1");
        assert_eq!(p_reuse.value["request_set_id"], json!("set-1"));
        assert_eq!(p_reuse.value["business"]["id"], json!("set-1"));
        assert_eq!(p_reuse.value["session_id"], json!("sess-1"));
    }
}
