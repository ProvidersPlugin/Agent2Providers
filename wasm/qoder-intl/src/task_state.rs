//! 国际版任务生命周期状态：按账号域 `state.v1` 持久化，上限 32 条、空闲 30 分钟过期。
//! 宿主状态不可用（如降级或原生单测）时回退为确定性 UUID，保证同一轮工具循环稳定复用 task id。
use super::util;
use agent2api_wasm_sdk::{
    json,
    state::{self, Scope},
    Value,
};
use sha2::{Digest, Sha256};

const STATE_KEY: &str = "qoder-intl-task-state";
const TASK_MAX: usize = 32;
const TASK_IDLE_MS: i64 = 1_800_000;
const MAX_CAS_RETRIES: usize = 3;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Task {
    pub id: String,
    pub begin_at: i64,
    pub answered: bool,
}

impl Task {
    pub fn stage(&self) -> &'static str {
        if self.answered {
            "processing"
        } else {
            "start"
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct TaskRecord {
    key: String,
    id: String,
    begin: i64,
    used: i64,
    answered: bool,
}

pub(crate) fn format_uuid(mut bytes: [u8; 16]) -> String {
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let hex: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..]
    )
}

pub(crate) fn strip_cache_control(content: &Value) -> Value {
    match content {
        Value::Array(parts) => Value::Array(
            parts
                .iter()
                .map(|part| match part.as_object() {
                    Some(object) if object.contains_key("cache_control") => {
                        let mut cleaned = object.clone();
                        cleaned.remove("cache_control");
                        Value::Object(cleaned)
                    }
                    _ => part.clone(),
                })
                .collect(),
        ),
        other => other.clone(),
    }
}

pub fn prompt_key(messages: &[Value]) -> String {
    let body = match messages.first() {
        Some(first) if first["role"] == "system" => &messages[1..],
        _ => messages,
    };
    let found = body
        .iter()
        .enumerate()
        .rev()
        .find(|(_, row)| row["role"] == "user");
    let (index, content) = match found {
        Some((idx, row)) => (idx as i64, strip_cache_control(&row["content"])),
        None => (-1, Value::Null),
    };
    let mut hasher = Sha256::new();
    hasher.update(b"qoder-task");
    hasher.update([0]);
    hasher.update(index.to_string().as_bytes());
    hasher.update([0]);
    hasher.update(content.to_string().as_bytes());
    format!("{:x}", hasher.finalize())
}

fn entry_key(session_id: &str, prompt_key: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(session_id.as_bytes());
    hasher.update([0]);
    hasher.update(prompt_key.as_bytes());
    format!("{:x}", hasher.finalize())
}

pub(crate) fn deterministic_id(session_id: &str, prompt_key: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"qoder-task-id");
    hasher.update([0]);
    hasher.update(session_id.as_bytes());
    hasher.update([0]);
    hasher.update(prompt_key.as_bytes());
    let digest = hasher.finalize();
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    format_uuid(bytes)
}

fn parse_entries(snapshot: &state::Snapshot, now: i64) -> Vec<TaskRecord> {
    if !snapshot.compatible {
        return Vec::new();
    }
    let Some(rows) = snapshot.value["entries"].as_array() else {
        return Vec::new();
    };
    rows.iter()
        .filter_map(|row| {
            let key = row["k"].as_str().filter(|value| !value.is_empty())?;
            let id = row["id"].as_str().filter(|value| !value.is_empty())?;
            let begin = row["begin"].as_i64()?;
            let used = row["used"].as_i64()?;
            if now.saturating_sub(used) > TASK_IDLE_MS {
                return None;
            }
            Some(TaskRecord {
                key: key.to_string(),
                id: id.to_string(),
                begin,
                used,
                answered: row["answered"].as_bool().unwrap_or(false),
            })
        })
        .collect()
}

fn to_value(entries: &[TaskRecord]) -> Value {
    json!({
        "entries": entries
            .iter()
            .map(|entry| {
                json!({
                    "k": entry.key,
                    "id": entry.id,
                    "begin": entry.begin,
                    "used": entry.used,
                    "answered": entry.answered,
                })
            })
            .collect::<Vec<_>>()
    })
}

fn upsert_entry(
    entries: &mut Vec<TaskRecord>,
    key: &str,
    now: i64,
    make_id: impl FnOnce() -> String,
) -> Task {
    entries.retain(|entry| now.saturating_sub(entry.used) <= TASK_IDLE_MS);
    let record = if let Some(pos) = entries.iter().position(|entry| entry.key == key) {
        let mut existing = entries.remove(pos);
        existing.used = now;
        existing
    } else {
        TaskRecord {
            key: key.to_string(),
            id: make_id(),
            begin: now,
            used: now,
            answered: false,
        }
    };
    let task = Task {
        id: record.id.clone(),
        begin_at: record.begin,
        answered: record.answered,
    };
    entries.push(record);
    while entries.len() > TASK_MAX {
        let Some(oldest) = entries
            .iter()
            .enumerate()
            .min_by_key(|(_, entry)| entry.used)
            .map(|(index, _)| index)
        else {
            break;
        };
        entries.remove(oldest);
    }
    task
}

fn mark_entry_answered(entries: &mut Vec<TaskRecord>, key: &str, task_id: &str, now: i64) -> bool {
    entries.retain(|entry| now.saturating_sub(entry.used) <= TASK_IDLE_MS);
    let Some(pos) = entries
        .iter()
        .position(|entry| entry.key == key && entry.id == task_id)
    else {
        return false;
    };
    let mut existing = entries.remove(pos);
    existing.answered = true;
    existing.used = now;
    entries.push(existing);
    true
}

pub fn resolve_at(session_id: &str, prompt_key: &str, now: i64) -> Task {
    let key = entry_key(session_id, prompt_key);
    let fallback = || Task {
        id: deterministic_id(session_id, prompt_key),
        begin_at: now,
        answered: false,
    };
    let mut fresh_id: Option<String> = None;
    for _ in 0..MAX_CAS_RETRIES {
        let Ok(before) = state::get(Scope::Account, STATE_KEY, 1) else {
            return fallback();
        };
        let mut entries = parse_entries(&before, now);
        let task = upsert_entry(&mut entries, &key, now, || {
            fresh_id
                .get_or_insert_with(|| {
                    util::uuid().unwrap_or_else(|_| deterministic_id(session_id, prompt_key))
                })
                .clone()
        });
        match state::compare_exchange(
            Scope::Account,
            STATE_KEY,
            1,
            before.revision,
            to_value(&entries),
            TASK_IDLE_MS,
        ) {
            Ok(true) => return task,
            Ok(false) => continue,
            Err(_) => return fallback(),
        }
    }
    if let Ok(latest) = state::get(Scope::Account, STATE_KEY, 1) {
        if let Some(entry) = parse_entries(&latest, now)
            .into_iter()
            .find(|entry| entry.key == key)
        {
            return Task {
                id: entry.id,
                begin_at: entry.begin,
                answered: entry.answered,
            };
        }
    }
    fallback()
}

pub fn mark_answered(session_id: &str, prompt_key: &str, task_id: &str) {
    let key = entry_key(session_id, prompt_key);
    let now = util::now().unwrap_or(0);
    for _ in 0..MAX_CAS_RETRIES {
        let Ok(before) = state::get(Scope::Account, STATE_KEY, 1) else {
            return;
        };
        let mut entries = parse_entries(&before, now);
        if !mark_entry_answered(&mut entries, &key, task_id, now) {
            return;
        }
        match state::compare_exchange(
            Scope::Account,
            STATE_KEY,
            1,
            before.revision,
            to_value(&entries),
            TASK_IDLE_MS,
        ) {
            Ok(true) => return,
            Ok(false) => continue,
            Err(_) => return,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn task_reuses_id_across_tool_loop_and_flips_stage_after_answer() {
        let mut entries = Vec::new();
        let turn1 = vec![
            json!({ "role": "system", "content": [{ "type": "text", "text": "sys" }] }),
            json!({ "role": "user", "content": [{ "type": "text", "text": "fix bug", "cache_control": { "type": "ephemeral" } }] }),
        ];
        let turn2 = vec![
            json!({ "role": "system", "content": [{ "type": "text", "text": "sys" }] }),
            json!({ "role": "user", "content": [{ "type": "text", "text": "fix bug" }] }),
            json!({ "role": "assistant", "content": " ", "tool_calls": [{ "id": "c1", "type": "function", "function": { "name": "bash", "arguments": "{}" } }] }),
            json!({ "role": "tool", "tool_call_id": "c1", "content": "ok" }),
        ];
        let p1 = prompt_key(&turn1);
        let p2 = prompt_key(&turn2);
        assert_eq!(p1, p2);
        let key = entry_key("sess-1", &p1);
        let first = upsert_entry(&mut entries, &key, 1_000, || deterministic_id("sess-1", &p1));
        assert!(is_uuid(&first.id));
        assert_eq!(first.stage(), "start");

        // 未标记已回答前（如失败请求），阶段仍为 start
        let retry = upsert_entry(&mut entries, &key, 1_500, || "unused".into());
        assert_eq!(retry.id, first.id);
        assert_eq!(retry.begin_at, first.begin_at);
        assert_eq!(retry.stage(), "start");

        assert!(mark_entry_answered(&mut entries, &key, &first.id, 2_000));
        let second = upsert_entry(&mut entries, &key, 2_500, || "unused".into());
        assert_eq!(second.id, first.id);
        assert_eq!(second.begin_at, first.begin_at);
        assert_eq!(second.stage(), "processing");

        // 同一会话换新用户提示词 -> 新任务且阶段回到 start
        let turn3 = vec![
            json!({ "role": "system", "content": [{ "type": "text", "text": "sys" }] }),
            json!({ "role": "user", "content": [{ "type": "text", "text": "fix bug" }] }),
            json!({ "role": "assistant", "content": "done" }),
            json!({ "role": "user", "content": [{ "type": "text", "text": "add tests", "cache_control": { "type": "ephemeral" } }] }),
        ];
        let p3 = prompt_key(&turn3);
        let key3 = entry_key("sess-1", &p3);
        let third = upsert_entry(&mut entries, &key3, 3_000, || deterministic_id("sess-1", &p3));
        assert_ne!(third.id, first.id);
        assert_eq!(third.begin_at, 3_000);
        assert_eq!(third.stage(), "start");
    }

    #[test]
    fn task_entries_are_bounded_by_count_and_idle_ttl() {
        let mut entries = Vec::new();
        let now = 1_000_000_000_i64;
        let first_key = entry_key("s", "task-0");
        let first = upsert_entry(&mut entries, &first_key, now, || {
            deterministic_id("s", "first")
        });
        for i in 1..=(TASK_MAX + 10) {
            let k = entry_key("s", &format!("task-{i}"));
            upsert_entry(&mut entries, &k, now + i as i64, || {
                deterministic_id("s", &format!("id-{i}"))
            });
        }
        assert_eq!(entries.len(), TASK_MAX);
        // 最早的 task-0 已被淘汰，再次出现会新建不同 id
        let recreated = upsert_entry(&mut entries, &first_key, now + 100, || {
            deterministic_id("s", "recreated")
        });
        assert_ne!(recreated.id, first.id);

        // 空闲未超过 TTL 时复用；超过 TTL 后清理并新建
        let late = now + 200;
        let long_key = entry_key("s", "long");
        let kept = upsert_entry(&mut entries, &long_key, late, || {
            deterministic_id("s", "long-1")
        });
        let still_kept = upsert_entry(&mut entries, &long_key, late + TASK_IDLE_MS - 1, || {
            deterministic_id("s", "long-2")
        });
        assert_eq!(still_kept.id, kept.id);

        let expired = upsert_entry(&mut entries, &long_key, late + 2 * TASK_IDLE_MS, || {
            deterministic_id("s", "long-3")
        });
        assert_ne!(expired.id, kept.id);
        assert_eq!(entries.len(), 1);
    }

    #[test]
    fn resolve_at_falls_back_deterministically_without_host() {
        let a = resolve_at("sess-a", "prompt-1", 123);
        let b = resolve_at("sess-a", "prompt-1", 456);
        let c = resolve_at("sess-a", "prompt-2", 456);
        let d = resolve_at("sess-b", "prompt-1", 456);
        assert!(is_uuid(&a.id));
        assert_eq!(a.id, b.id);
        assert_eq!(a.stage(), "start");
        assert_ne!(a.id, c.id);
        assert_ne!(a.id, d.id);
    }
}
