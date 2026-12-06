//! 官方 `agy` 令牌续期与回写：续期交由官方 `agy` 二进制执行，不直接发 Google OAuth 请求。
//! 兼容旧版凭证：刷新后通过 CAS 安全写回最新访问令牌与有效期。

use super::{account, credentials, settings, util};
use agent2api_wasm_sdk::{antigravity_acp, AccountLock, Result, Value};

pub fn persist_patch(record: Value, patch: &Value) -> Value {
    if !patch.is_object() || patch.as_object().is_some_and(|m| m.is_empty()) {
        return record;
    }
    account::update(record.clone(), patch).unwrap_or(record)
}

pub fn locked(record: Value, force: bool) -> Result<Value> {
    let secret = credentials::parse(&record["secret"])?;
    if !force && !credentials::needs_refresh(&secret, util::now()?) {
        credentials::token(&secret)?;
        return Ok(record);
    }
    let reply = antigravity_acp::refresh(force, settings::agy_path().as_deref())?;
    let patch = &reply["token"];
    if !patch.is_object() || patch.as_object().is_some_and(|m| m.is_empty()) {
        return Ok(record);
    }
    account::update(record, patch)
}

pub fn ensure(force: bool, observed: Option<&Value>) -> Result<Value> {
    let before = account::current()?;
    let expected = observed.unwrap_or(&before["secret"]);
    let _lock = AccountLock::acquire()?;
    let latest = account::current()?;
    if latest["identity"] != before["identity"] {
        return Err(util::conflict());
    }
    if latest["secret"] != *expected && force {
        let secret = credentials::parse(&latest["secret"])?;
        if !credentials::needs_refresh(&secret, util::now()?) {
            credentials::token(&secret)?;
            return Ok(latest);
        }
    }
    locked(latest, force)
}

pub fn expiring(min_lead_ms: i64) -> Result<bool> {
    let record = account::current()?;
    let secret = credentials::parse(&record["secret"])?;
    Ok(credentials::needs_refresh_within(
        &secret,
        util::now()?,
        min_lead_ms,
    ))
}
