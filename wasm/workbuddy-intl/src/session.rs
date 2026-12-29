//! 一次性刷新先持久记录“已提交”，失败/取消后不重放旧refreshToken；新token暂存secret内。
//! 身份核对通过才CAS替换原凭据；展示字段变化可合并，uid/企业/授权身份不能跨号替换。
use super::{account, endpoints, headers, network, refresh_identity, util};
use agent2api_wasm_sdk::{
    self as sdk, json,
    state::{self, Scope, Snapshot},
    AccountLock, Error, Result, Value,
};

const KEY: &str = "refresh-journal";
#[derive(Clone)]
pub struct Session {
    pub record: Value,
    pub secret: Value,
}
impl Session {
    pub fn token(&self) -> &str {
        self.secret["accessToken"].as_str().unwrap_or("")
    }
    pub fn refresh(&self) -> &str {
        self.secret["refreshToken"].as_str().unwrap_or("")
    }
    pub fn endpoint(&self) -> Result<String> {
        endpoints::endpoint(&self.secret)
    }
    pub fn secrets(&self) -> [&str; 2] {
        [self.token(), self.refresh()]
    }
    pub fn stamp(&self) -> String {
        util::hash(&json!({ "auth": account::authority(&self.secret), "token": self.token(), "refresh": self.refresh() }).to_string())
    }
}
fn snapshot_with_lock(already_locked: bool) -> Result<Session> {
    let record = account::record()?;
    let secret = account::parse(&record["secret"], record["secret"]["name"].as_str())?;
    let (record, secret) = account::ensure_device(&record, secret, already_locked)?;
    Ok(Session { record, secret })
}
pub fn snapshot() -> Result<Session> {
    snapshot_with_lock(false)
}
fn snapshot_locked() -> Result<Session> {
    snapshot_with_lock(true)
}
fn expiring_within(secret: &Value, min_lead_ms: i64) -> bool {
    let lead = 300_000_i64.max(min_lead_ms.max(0));
    util::integer(&secret["expiresAt"])
        .filter(|v| *v > 0)
        .is_some_and(|v| v.saturating_sub(lead) <= sdk::now())
}
fn expiring(secret: &Value) -> bool {
    expiring_within(secret, 0)
}
fn refreshable(secret: &Value) -> bool {
    !util::text(secret, &["refreshToken"]).is_empty()
        && util::integer(&secret["refreshExpiresAt"]).is_none_or(|at| at <= 0 || at > sdk::now())
}
pub fn is_expiring(min_lead_ms: i64) -> Result<bool> {
    let current = snapshot()?;
    Ok(refreshable(&current.secret) && expiring_within(&current.secret, min_lead_ms))
}
pub fn ensure(force: bool) -> Result<Session> {
    let current = snapshot()?;
    if !force && (!expiring(&current.secret) || current.refresh().is_empty()) {
        return Ok(current);
    }
    let lock = AccountLock::acquire()?;
    let latest = snapshot_locked()?;
    if !account::same_auth(&current.secret, &latest.secret) {
        return Ok(latest);
    }
    let result = refresh_locked(latest, &lock);
    match result {
        // 兼容原临期失败仍可尝试未过期的accessToken，但未知刷新状态不再重发旧refresh；
        // 若续期明确被上游吊销/失效（refresh_token_expired），立即上抛以标记需重登。
        Err(ref err)
            if !force
                && err.code.as_deref() != Some("refresh_token_expired")
                && util::integer(&current.secret["expiresAt"])
                    .is_some_and(|at| at > sdk::now()) =>
        {
            let latest = snapshot_locked()?;
            if account::same_auth(&current.secret, &latest.secret) {
                Ok(latest)
            } else {
                Err(Error::http(409, "WorkBuddy续期期间凭据已变化，请重试"))
            }
        }
        result => result,
    }
}
pub fn ensure_locked(lock: &AccountLock) -> Result<Session> {
    let current = snapshot_locked()?;
    if expiring(&current.secret) && !current.refresh().is_empty() {
        let previous = current.clone();
        match refresh_locked(current, lock) {
            Err(ref err)
                if err.code.as_deref() != Some("refresh_token_expired")
                    && util::integer(&previous.secret["expiresAt"])
                        .is_some_and(|at| at > sdk::now()) =>
            {
                let latest = snapshot_locked()?;
                if account::same_auth(&previous.secret, &latest.secret) {
                    Ok(latest)
                } else {
                    Err(Error::http(409, "国际续期期间凭据已变化，请重试"))
                }
            }
            result => result,
        }
    } else {
        Ok(current)
    }
}
pub fn refresh_locked_after_rejection(previous: &Session, lock: &AccountLock) -> Result<Session> {
    let current = snapshot_locked()?;
    if !account::same_auth(&previous.secret, &current.secret) {
        return Ok(current);
    }
    refresh_locked(current, lock)
}

fn journal() -> Result<Snapshot> {
    let value = state::get(Scope::Account, KEY, 1)?;
    if !value.compatible {
        return Err(Error::http(409, "WorkBuddy续期台账格式已变化，请重新登录"));
    }
    Ok(value)
}
fn save_journal(before: &Snapshot, value: Value) -> Result<()> {
    if !state::compare_exchange(Scope::Account, KEY, 1, before.revision, value, 0)? {
        return Err(Error::http(409, "WorkBuddy续期状态已更新"));
    }
    Ok(())
}
fn uncertain() -> Error {
    Error::http(
        409,
        "WorkBuddy上次续期结果未确认，未重放一次性刷新令牌，请重新登录",
    )
    .with_code("refresh_outcome_uncertain")
}
fn release_submitted_journal(stamp: &str) {
    let Ok(current) = journal() else {
        return;
    };
    if current.value["source"] == stamp && current.value["phase"] == "submitted" {
        let _ = save_journal(&current, Value::Null);
    }
}
fn should_release_journal(raw_status: Option<u16>, error: &Error) -> bool {
    let Some(status) = raw_status else {
        // 尚未收到响应头：仅在请求确认未发出（本地拦截/参数错误/代理配置不可用）时释放，
        // 网络超时、连接中断等结果不明的传输错误必须保留台账，避免重放一次性刷新令牌。
        return matches!(
            error.code.as_deref(),
            Some("forbidden" | "bad_params" | "account_proxy_unavailable")
        );
    };
    if matches!(status, 408 | 504) || matches!(error.code.as_deref(), Some("timeout" | "aborted")) {
        return false;
    }
    if error.code.as_deref() == Some("refresh_token_expired") {
        return true;
    }
    if matches!(status, 400 | 401 | 403 | 404 | 405 | 429 | 503) {
        return true;
    }
    // 2xx / 500 / 502 只有在解析出明确上游业务错误码时才释放；
    // 空回包、非 JSON 网关错或响应读取中断均按结果不明保留台账。
    error.upstream_code.is_some()
}
fn refresh_locked(current: Session, _lock: &AccountLock) -> Result<Session> {
    if current.refresh().is_empty() {
        return Err(
            Error::http(401, "WorkBuddy没有刷新凭据，请重新登录")
                .with_code("refresh_token_expired"),
        );
    }
    let stamp = current.stamp();
    let previous = journal()?;
    let pending = &current.record["secret"]["workbuddyPendingRefresh"];
    let next = if pending["source"] == stamp && pending["auth"].is_object() {
        // 新凭据已在secret落库时优先恢复；不能因外部状态丢失重放旧refreshToken。
        pending["auth"].clone()
    } else if previous.value["source"] == stamp {
        return Err(uncertain());
    } else {
        if !refreshable(&current.secret) {
            return Err(
                Error::http(401, "WorkBuddy国际刷新凭据已到期，请重新登录")
                    .with_code("refresh_token_expired"),
            );
        }
        let mut request_headers = headers::refresh(&current.secret)?;
        let endpoint = current.endpoint()?;
        request_headers["X-Refresh-Token"] = json!(current.refresh());
        save_journal(
            &previous,
            json!({ "source": stamp, "phase": "submitted", "at": sdk::now() }),
        )?;
        let http_response = match network::open_timeout(
            "POST",
            &endpoint,
            &format!("{}/auth/token/refresh", endpoints::AUTH),
            request_headers,
            Some(&json!({})),
            30_000,
        ) {
            Ok(response) => response,
            Err(error) => {
                if should_release_journal(None, &error) {
                    release_submitted_journal(&stamp);
                }
                return Err(error);
            }
        };
        let raw_status = http_response.status;
        let response = match network::read_refresh(http_response, 4 * 1024 * 1024, &current.secrets())
        {
            Ok(reply) => reply,
            Err(error) => {
                if should_release_journal(Some(raw_status), &error) {
                    release_submitted_journal(&stamp);
                }
                return Err(error);
            }
        };
        if matches!(response.status, 404 | 405) {
            release_submitted_journal(&stamp);
            return Err(Error::http(
                response.status,
                "WorkBuddy国际版续期接口不存在，请检查国际账号端点，而不是反复重登录",
            ));
        }
        let data = match response.checked_refresh(&current.secrets()) {
            Ok(data) => data,
            Err(error) => {
                if should_release_journal(Some(raw_status), &error) {
                    release_submitted_journal(&stamp);
                }
                return Err(error);
            }
        };
        let mut next = data.clone();
        let token = util::strip(&util::text(&data, &["accessToken"]));
        if token.is_empty() || token == current.token() {
            return Err(Error::http(502, "WorkBuddy续期未返回新的访问凭据"));
        }
        next["accessToken"] = json!(token);
        let mut parse_input = json!({ "account": current.secret, "auth": next, "endpoint": current.secret["endpoint"] });
        for key in ["deviceId", "machineId"] {
            if let Some(value) = current.secret.get(key) {
                parse_input[key] = value.clone();
            }
        }
        let parsed = account::parse(&parse_input, current.secret["name"].as_str())?;
        for key in [
            "accessToken",
            "refreshToken",
            "domain",
            "tokenType",
            "expiresAt",
            "refreshExpiresAt",
        ] {
            if let Some(value) = parsed.get(key) {
                next[key] = value.clone();
            }
        }
        let now = sdk::now();
        for (absolute, relative) in [
            ("expiresAt", "expiresIn"),
            ("refreshExpiresAt", "refreshExpiresIn"),
        ] {
            if let Some(at) = util::expires(&data, absolute, relative, now) {
                next[absolute] = json!(at);
            }
        }
        let latest = snapshot_locked()?;
        if !account::same_auth(&current.secret, &latest.secret) {
            return Ok(latest);
        }
        let mut secret = latest.record["secret"].clone();
        secret["workbuddyPendingRefresh"] = json!({ "source": stamp, "auth": next });
        if !account::save(&latest.record, &secret)? {
            return Err(uncertain());
        }
        let journal = journal()?;
        save_journal(
            &journal,
            json!({ "source": stamp, "phase": "ready", "at": now }),
        )?;
        next
    };
    let verified = refresh_identity::verify(&current.secret, &next)?;
    let mut candidate = current.secret.clone();
    for key in [
        "accessToken",
        "refreshToken",
        "expiresAt",
        "refreshExpiresAt",
    ] {
        if let Some(value) = next
            .get(key)
            .filter(|v| !v.is_null() && !v.as_str().is_some_and(|s| s.is_empty()))
        {
            candidate[key] = value.clone();
        }
    }
    for key in [
        "type",
        "oneidAccountId",
        "departmentFullName",
        "idp",
        "domain",
        "tokenType",
        "nickname",
        "enterpriseName",
    ] {
        if let Some(value) = verified.get(key) {
            candidate[key] = value.clone();
        }
    }
    for key in ["deviceId", "machineId"] {
        if let Some(value) = current.secret.get(key) {
            candidate[key] = value.clone();
        }
    }
    let candidate = account::parse(&candidate, current.secret["name"].as_str())?;
    for _ in 0..3 {
        let latest = snapshot_locked()?;
        if !account::same_auth(&current.secret, &latest.secret) {
            return Ok(latest);
        }
        let mut secret = latest.record["secret"].clone();
        for key in [
            "accessToken",
            "refreshToken",
            "expiresAt",
            "refreshExpiresAt",
        ] {
            if let Some(value) = candidate
                .get(key)
                .filter(|v| !v.is_null() && !v.as_str().is_some_and(|s| s.is_empty()))
            {
                secret[key] = value.clone();
            }
        }
        for key in [
            "type",
            "oneidAccountId",
            "departmentFullName",
            "idp",
            "domain",
            "tokenType",
            "nickname",
            "enterpriseName",
            "deviceId",
            "machineId",
        ] {
            if let Some(value) = candidate.get(key) {
                secret[key] = value.clone();
            }
        }
        if let Some(fields) = secret.as_object_mut() {
            fields.remove("workbuddyPendingRefresh");
        }
        if account::save(&latest.record, &secret)? {
            let journal = journal()?;
            let _ = save_journal(
                &journal,
                json!({ "source": stamp, "phase": "committed", "at": sdk::now() }),
            );
            return snapshot_locked();
        }
    }
    Err(Error::http(
        409,
        "WorkBuddy续期凭据已取得但未能完成保存，请重新发起续期或登录",
    ))
}
pub fn check(current: &Session) -> Result<()> {
    let latest = snapshot()?;
    let mut latest_authority = account::authority(&latest.secret);
    let mut original_authority = account::authority(&current.secret);
    for authority in [&mut latest_authority, &mut original_authority] {
        if let Some(domain) = authority["domain"].as_str() {
            authority["domain"] = json!(account::canonical_domain(domain));
        }
    }
    if latest_authority != original_authority {
        return Err(Error::http(
            409,
            "WorkBuddy账号身份已变化，本次结果未写给另一身份",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::should_release_journal;
    use agent2api_wasm_sdk::Error;

    #[test]
    fn releases_journal_only_when_refresh_token_definitely_not_consumed() {
        assert!(should_release_journal(
            None,
            &Error::http(502, "proxy").with_code("account_proxy_unavailable")
        ));
        assert!(should_release_journal(
            None,
            &Error::http(403, "blocked").with_code("forbidden")
        ));
        assert!(!should_release_journal(
            None,
            &Error::http(504, "timeout").with_code("timeout")
        ));
        assert!(!should_release_journal(
            None,
            &Error::http(502, "network").with_code("internal")
        ));

        assert!(should_release_journal(
            Some(401),
            &Error::http(401, "WorkBuddy未返回合法JSON")
        ));
        assert!(should_release_journal(
            Some(429),
            &Error::http(429, "限流").with_code("workbuddy_upstream")
        ));
        assert!(should_release_journal(
            Some(503),
            &Error::http(503, "busy").with_code("workbuddy_upstream")
        ));
        assert!(!should_release_journal(
            Some(408),
            &Error::http(408, "timeout")
        ));
        assert!(!should_release_journal(
            Some(504),
            &Error::http(504, "gateway timeout")
        ));
        assert!(!should_release_journal(
            Some(200),
            &Error::http(502, "WorkBuddy未返回合法JSON")
        ));
        assert!(!should_release_journal(
            Some(502),
            &Error::http(502, "WorkBuddy未返回合法JSON")
        ));

        let mut biz_busy = Error::http(429, "繁忙").with_code("workbuddy_upstream");
        biz_busy.upstream_code = Some(14003);
        assert!(should_release_journal(Some(200), &biz_busy));

        let mut biz_500 = Error::http(500, "内部错").with_code("workbuddy_upstream");
        biz_500.upstream_code = Some(6001);
        assert!(should_release_journal(Some(500), &biz_500));

        // 明确被上游吊销/失效的刷新错误必须释放 submitted 台账，避免后续被 refresh_outcome_uncertain 盖掉。
        let revoked_401 = Error::http(401, "revoked").with_code("refresh_token_expired");
        assert!(should_release_journal(Some(401), &revoked_401));
        assert!(should_release_journal(Some(200), &revoked_401));
        assert!(should_release_journal(Some(500), &revoked_401));
    }
}
