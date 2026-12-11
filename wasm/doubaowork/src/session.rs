//! 按本地会话保存上游会话标识，续聊时回填 conversation_id / section_id / last_message_index。
//! 仅保存可从上游 ack 处证实的字段；读不到或格式不符时一律按“无状态”处理，退回新建会话。

use agent2api_wasm_sdk::{
    json,
    state::{self, Scope},
    Result, Value,
};

use crate::util;

const SCHEMA: u32 = 1;
const PREFIX: &str = "chat.v1.";
const TTL_MS: i64 = 14 * 24 * 60 * 60 * 1000;

pub struct Stored {
    pub conversation_id: String,
    pub section_id: String,
    pub latest_index: u64,
    pub count: usize,
    pub digest: String,
}

/// 只对用户/系统等非助手消息取摘要：助手回复由客户端回传时可能被规范化空白，
/// 用它做前缀校验会让正常续聊误判为“历史被改写”。
pub fn digest(messages: &[Value]) -> String {
    let kept = messages
        .iter()
        .filter(|message| message["role"].as_str() != Some("assistant"))
        .cloned()
        .collect::<Vec<_>>();
    util::digest(Value::Array(kept).to_string().as_bytes())
}

/// 账号 + 模型 + 首条消息派生稳定键；同一会话的后续轮次因此落在同一条记录上。
pub fn key(account: &str, model: &str, first: &Value) -> String {
    let seed = format!("{account}|{model}|{first}");
    format!("{PREFIX}{}", util::digest(seed.as_bytes()))
}

pub fn load(key: &str) -> Option<Stored> {
    let snapshot = state::get(Scope::Account, key, SCHEMA).ok()?;
    if snapshot.value.is_null() {
        return None;
    }
    let value = &snapshot.value;
    if value["v"].as_u64() != Some(1) {
        return None;
    }
    let conversation_id = value["conversation_id"].as_str()?.to_string();
    let section_id = value["section_id"].as_str()?.to_string();
    if conversation_id.is_empty()
        || conversation_id.len() > 64
        || section_id.is_empty()
        || section_id.len() > 64
    {
        return None;
    }
    let latest_index = value["latest_index"].as_u64()?;
    let count = usize::try_from(value["count"].as_u64()?).ok()?;
    let digest = value["digest"].as_str()?.to_string();
    if count == 0 || digest.len() != 64 || latest_index == 0 {
        return None;
    }
    Some(Stored {
        conversation_id,
        section_id,
        latest_index,
        count,
        digest,
    })
}

pub fn save(key: &str, stored: &Stored) -> Result<()> {
    let value = json!({
        "v": 1,
        "conversation_id": &stored.conversation_id,
        "section_id": &stored.section_id,
        "latest_index": stored.latest_index,
        "count": stored.count,
        "digest": &stored.digest,
    });
    let snapshot = state::get(Scope::Account, key, SCHEMA)?;
    if state::compare_exchange(
        Scope::Account,
        key,
        SCHEMA,
        snapshot.revision,
        value.clone(),
        TTL_MS,
    )? {
        return Ok(());
    }
    let snapshot = state::get(Scope::Account, key, SCHEMA)?;
    state::compare_exchange(Scope::Account, key, SCHEMA, snapshot.revision, value, TTL_MS)
        .map(|_| ())
}
