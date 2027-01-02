//! 每日奖励先核对本地台账与当日账单，再读取 setting_info：
//! - 新版 daily_point_claim.enabled == true 时走 prepare -> 交互式阿里云 V2 验证码 -> daily-claim；
//! - 旧版/组织自动发放路径仍以账单中的北京时间今日 daily_grant 为准。
//! 首次电脑/手机奖励在 onboarding 独立入口，不塞进每日调度。

use super::{config, credentials::Credential, errors, ledger, network, session, util, verification};
use agent2api_wasm_sdk::{self as sdk, json, state, AccountLock, Error, Result, Value};

const UNCONFIRMED_CONVERSATION: &str = "raccoon-daily-unconfirmed";
const UNCONFIRMED_KEY: &str = "pending";
const UNCONFIRMED_TTL_MS: i64 = 120_000;
const CHECKIN_BUDGET_MS: i64 = 110_000;
const MAX_CAPTCHA_ATTEMPTS: usize = 3;
const MAX_TOKEN_REFRESH_ATTEMPTS: usize = 2;
const MAX_TOTAL_SUBMIT_ATTEMPTS: usize = 4;
const MIN_CAPTCHA_RETRY_REMAINING_MS: i64 = 20_000;
/// `verification::prepare` 固定预留 25 秒尾留且要求租约不少于 5 秒，总计需 30 秒才能再起一轮验证。
const MIN_TOKEN_REFRESH_REMAINING_MS: i64 = 30_000;

fn page_headers() -> Result<Value> {
    let mut headers = config::page(false)?;
    headers["Accept"] = json!("application/json");
    headers["X-Raccoon-Language"] = json!("zh");
    Ok(headers)
}

fn bill_day(item: &Value) -> Option<String> {
    let raw = item
        .get("grant_at")
        .or_else(|| item.get("created_at"))?
        .as_str()?;
    chrono::DateTime::parse_from_rfc3339(raw)
        .ok()
        .map(|date| util::day(date.timestamp_millis()))
        .or_else(|| raw.get(..10).map(str::to_string))
}

fn grant(item: &Value, today: &str) -> Option<Value> {
    let kind = item["biz_type"].as_str();
    let name = item["event_name"].as_str().unwrap_or("");
    let points = util::integer(&item["points"])?;
    if !(kind == Some("daily_grant") || kind.is_none() && name == "每日积分发放")
        || points <= 0
        || bill_day(item).as_deref() != Some(today)
    {
        return None;
    }
    let at = item["created_at"].as_str().unwrap_or("");
    Some(json!({
        "name": name,
        "points": points,
        "at": at.get(11..19).unwrap_or(""),
        "expireAt": item["expire_at"]
    }))
}

fn bills(credential: &Credential, today: &str) -> Result<Vec<Value>> {
    let mut cursor = String::new();
    let mut seen = std::collections::HashSet::new();
    let mut result = Vec::new();
    for _ in 0..5 {
        let mut query = url::form_urlencoded::Serializer::new(String::new());
        query
            .append_pair("paging.limit", "20")
            .append_pair("type", "all");
        if !cursor.is_empty() {
            query.append_pair("cursor", &cursor);
        }
        let data = network::request(
            "GET",
            &format!("/api/web/points/v2/bills?{}", query.finish()),
            &credential.token,
            &credential.org,
            json!({ "Accept": "application/json" }),
            None,
        )?;
        let rows = data["items"]
            .as_array()
            .ok_or_else(|| Error::http(502, "积分账单缺少items"))?;
        let past = rows
            .iter()
            .any(|item| bill_day(item).is_some_and(|day| day.as_str() < today));
        result.extend(rows.iter().filter_map(|item| grant(item, today)));
        if past || rows.is_empty() {
            break;
        }
        let next = data
            .get("next_cursor")
            .or_else(|| data.get("cursor"))
            .or_else(|| data.pointer("/paging/next_cursor"))
            .or_else(|| data.pointer("/paging/cursor"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let more = data
            .get("has_more")
            .or_else(|| data.pointer("/paging/has_more"))
            .and_then(Value::as_bool)
            .unwrap_or(!next.is_empty());
        if !more || next.is_empty() || !seen.insert(next.to_string()) {
            break;
        }
        cursor = next.into();
    }
    Ok(result)
}

fn sum_points(grants: &[Value]) -> i64 {
    grants
        .iter()
        .filter_map(|grant| util::integer(&grant["points"]))
        .fold(0i64, i64::saturating_add)
}

fn raw_with_iam(
    method: &str,
    path: &str,
    credential: &Credential,
    extra: Value,
    body: Option<&Value>,
    timeout_ms: u64,
) -> Result<network::Reply> {
    let mut reply = network::read(
        network::open_timeout(
            method,
            path,
            &credential.token,
            &credential.org,
            extra.clone(),
            body,
            timeout_ms,
        )?,
        4 * 1024 * 1024,
    )?;
    if !credential.token.is_empty() && errors::code(&reply.value) == Some(200_901) {
        super::iam::confirm(&credential.token)?;
        reply = network::read(
            network::open_timeout(
                method,
                path,
                &credential.token,
                &credential.org,
                extra,
                body,
                timeout_ms,
            )?,
            4 * 1024 * 1024,
        )?;
    }
    Ok(reply)
}

fn unconfirmed_active(binding: &str, today: &str) -> bool {
    let Ok(snapshot) = state::conversation_get(UNCONFIRMED_CONVERSATION, UNCONFIRMED_KEY, 1) else {
        return false;
    };
    if !snapshot.compatible || !snapshot.value.is_object() {
        return false;
    }
    let at = snapshot.value["at"].as_i64().unwrap_or(0);
    let now = sdk::now();
    snapshot.value["binding"] == binding
        && snapshot.value["day"] == today
        && at > 0
        && at <= now
        && now.saturating_sub(at) < UNCONFIRMED_TTL_MS
}

fn set_unconfirmed(binding: &str, today: &str, active: bool) {
    let Ok(snapshot) = state::conversation_get(UNCONFIRMED_CONVERSATION, UNCONFIRMED_KEY, 1) else {
        return;
    };
    let next = if active {
        json!({ "binding": binding, "day": today, "at": sdk::now() })
    } else {
        Value::Null
    };
    let _ = state::conversation_compare_exchange(
        UNCONFIRMED_CONVERSATION,
        UNCONFIRMED_KEY,
        1,
        snapshot.revision,
        next,
        UNCONFIRMED_TTL_MS,
    );
}

fn build_report(
    outcome: &str,
    points: i64,
    already: bool,
    message: String,
    grants: Vec<Value>,
    settings: &Value,
    grants_error: Option<String>,
) -> Value {
    let completed = matches!(outcome, "claimed" | "done");
    json!({
        "outcome": outcome,
        "credit": (points > 0).then(|| format!("{points} 积分")),
        "streak": null,
        "message": message,
        "success": completed && !already,
        "alreadyCompleted": already,
        "msg": message,
        "grantsToday": grants,
        "settings": {
            "popups": settings["point_grant_popups"],
            "toast": settings["point_grant_toast"],
            "dailyPointClaim": settings["daily_point_claim"]
        },
        "grantsError": grants_error
    })
}

fn save_daily_ledger(binding: &str, ledger_status: &str, report: &mut Value) {
    let completed = matches!(ledger_status, "claimed" | "done");
    let message = report["message"].as_str().unwrap_or("");
    let value = json!({
        "at": sdk::now(),
        "completed": completed,
        "kind": "daily",
        "status": ledger_status,
        "message": message,
        "completedCount": if completed { 1 } else { 0 },
        "totalCount": 1,
        "sourcesComplete": completed,
        "report": report
    });
    if ledger::scoped_put("dailyCheckin", &value, binding).is_err() {
        util::warning(report, "本次到账核对不受影响，但每日台账未保存");
    }
}

fn is_auth_reply(reply: &network::Reply) -> bool {
    reply.status == 401 || errors::authentication(&reply.value)
}

fn check_identity(current: &session::Session, initial: &session::Session) -> Result<()> {
    if ledger::binding_of(&current.record) != ledger::binding_of(&initial.record)
        || current.credential.user != initial.credential.user
        || current.credential.org != initial.credential.org
    {
        return Err(Error::http(409, "小浣熊账号已变化，请重新签到"));
    }
    Ok(())
}

enum Preflight {
    Done(Value, &'static str),
    Ready {
        claim_token: String,
        expected_points: Option<i64>,
        settings: Value,
    },
}

enum PrepareOutcome {
    Token {
        claim_token: String,
        expected_points: Option<i64>,
    },
    Done(Value, &'static str),
}

enum ClaimSubmit {
    Done(Value, &'static str),
    CaptchaRetry,
    TokenExpired,
}

fn prepare_claim_token(
    credential: &Credential,
    binding: &str,
    today: &str,
    settings: &Value,
    daily_claim: &Value,
) -> Result<PrepareOutcome> {
    let prep_reply = raw_with_iam(
        "POST",
        "/api/web/points/v2/daily-claim/prepare",
        credential,
        page_headers()?,
        Some(&json!({})),
        20_000,
    )?;
    if is_auth_reply(&prep_reply) {
        return Err(errors::upstream(
            prep_reply.status,
            &prep_reply.value,
            &[credential.token.as_str()],
        ));
    }
    if errors::code(&prep_reply.value) == Some(1_000_204) {
        set_unconfirmed(binding, today, false);
        let (grants, error) = match bills(credential, today) {
            Ok(values) => (values, None),
            Err(error) if error.status == Some(401) => return Err(error),
            Err(error) => (Vec::new(), Some(error.message)),
        };
        let points = sum_points(&grants);
        let message = if points > 0 {
            format!("今日积分 +{points}")
        } else {
            "今日每日积分已领取".into()
        };
        let report = build_report("done", points, true, message, grants, settings, error);
        return Ok(PrepareOutcome::Done(report, "done"));
    }
    let prep_data = match network::data(prep_reply, &[credential.token.as_str()], true) {
        Ok(data) => data,
        Err(error) => {
            let report = build_report(
                "failed",
                0,
                false,
                format!("获取每日积分领取凭证失败：{}", error.message),
                Vec::new(),
                settings,
                None,
            );
            return Ok(PrepareOutcome::Done(report, "failed"));
        }
    };
    let claim_token = util::text(&prep_data, &["claim_token"]);
    if claim_token.is_empty() {
        let report = build_report(
            "failed",
            0,
            false,
            "小浣熊未返回有效的每日积分领取凭证".into(),
            Vec::new(),
            settings,
            None,
        );
        return Ok(PrepareOutcome::Done(report, "failed"));
    }
    let expected_points = util::integer(&prep_data["points"])
        .or_else(|| util::integer(&daily_claim["points"]))
        .filter(|points| *points > 0);
    Ok(PrepareOutcome::Token {
        claim_token,
        expected_points,
    })
}

fn preflight_locked(
    current: &session::Session,
    binding: &str,
    today: &str,
) -> Result<Preflight> {
    let old = ledger::scoped("dailyCheckin", binding)?;
    if old["completed"] == true
        && old["at"].as_i64().is_some_and(|at| util::day(at) == today)
        && old["report"].is_object()
    {
        let mut report = old["report"].clone();
        report["alreadyCompleted"] = json!(true);
        report["success"] = json!(false);
        report["outcome"] = json!("done");
        return Ok(Preflight::Done(report, "done"));
    }

    let previous = match bills(&current.credential, today) {
        Ok(values) => Some(values),
        Err(error) if error.status == Some(401) => return Err(error),
        Err(_) => None,
    };
    if let Some(rows) = &previous {
        let points = sum_points(rows);
        if points > 0 {
            let report = build_report(
                "done",
                points,
                true,
                format!("今日积分 +{points}"),
                rows.clone(),
                &Value::Null,
                None,
            );
            return Ok(Preflight::Done(report, "done"));
        }
    }

    super::iam::ensure_work_agreement(&current.credential.token)?;

    let path = if current.credential.org.is_empty() {
        "/api/web/office/v3/setting_info"
    } else {
        "/api/web/org/user/office/v1/setting_info"
    };
    let settings = network::request(
        "GET",
        path,
        &current.credential.token,
        &current.credential.org,
        page_headers()?,
        None,
    )?;

    let daily_claim = &settings["daily_point_claim"];
    if daily_claim["enabled"] == true {
        let status = daily_claim["status"].as_str().unwrap_or("");
        if status != "claimable" {
            let (grants, error) = match bills(&current.credential, today) {
                Ok(values) => (values, None),
                Err(error) if error.status == Some(401) => return Err(error),
                Err(error) => (Vec::new(), Some(error.message)),
            };
            let points = sum_points(&grants);
            if points > 0 {
                let report = build_report(
                    "done",
                    points,
                    true,
                    format!("今日积分 +{points}"),
                    grants,
                    &settings,
                    error,
                );
                return Ok(Preflight::Done(report, "done"));
            }
            if status == "claimed" {
                let report = build_report(
                    "done",
                    0,
                    true,
                    "今日每日积分已领取".into(),
                    grants,
                    &settings,
                    error,
                );
                return Ok(Preflight::Done(report, "done"));
            }
            let message = if status.is_empty() {
                "今日当前不可领取每日积分".into()
            } else {
                format!("今日当前不可领取每日积分（状态：{status}）")
            };
            let report = build_report("inactive", 0, false, message, grants, &settings, error);
            return Ok(Preflight::Done(report, "inactive"));
        }

        if unconfirmed_active(binding, today) {
            let report = build_report(
                "inactive",
                0,
                false,
                "上次每日积分领取结果仍在确认中，请稍后重新查询（未重复提交）".into(),
                Vec::new(),
                &settings,
                None,
            );
            return Ok(Preflight::Done(report, "confirming"));
        }

        match prepare_claim_token(&current.credential, binding, today, &settings, daily_claim)? {
            PrepareOutcome::Done(report, ledger_status) => {
                return Ok(Preflight::Done(report, ledger_status));
            }
            PrepareOutcome::Token {
                claim_token,
                expected_points,
            } => {
                return Ok(Preflight::Ready {
                    claim_token,
                    expected_points,
                    settings,
                });
            }
        }
    }

    // 兼容未切换新版弹窗领取的账号（沿用 setting_info 触发 + 账单核对）
    let (grants, error) = match bills(&current.credential, today) {
        Ok(values) => (values, None),
        Err(error) if error.status == Some(401) => return Err(error),
        Err(error) => (Vec::new(), Some(error.message)),
    };
    let points = sum_points(&grants);
    let (outcome, ledger_status, message) = if points > 0 {
        ("claimed", "claimed", format!("今日积分 +{points}"))
    } else if error.is_some() {
        ("failed", "failed", "未能核对今日入账".into())
    } else {
        ("inactive", "inactive", "今日未见积分入账，尚未确认领取".into())
    };
    let report = build_report(outcome, points, false, message, grants, &settings, error);
    Ok(Preflight::Done(report, ledger_status))
}

fn classify_submit_code(code: Option<i64>) -> Option<ClaimSubmit> {
    match code {
        Some(1_000_201) => Some(ClaimSubmit::CaptchaRetry),
        Some(1_000_203 | 1_000_207) => Some(ClaimSubmit::TokenExpired),
        _ => None,
    }
}

fn submit_daily_claim(
    credential: &Credential,
    binding: &str,
    today: &str,
    claim_token: &str,
    captcha_param: &str,
    settings: &Value,
) -> Result<ClaimSubmit> {
    let body = json!({
        "claim_token": claim_token,
        "captcha_param": captcha_param
    });
    let reply = match raw_with_iam(
        "POST",
        "/api/web/points/v2/daily-claim",
        credential,
        page_headers()?,
        Some(&body),
        20_000,
    ) {
        Ok(reply) => reply,
        Err(_) => {
            let (grants, error) = match bills(credential, today) {
                Ok(values) => (values, None),
                Err(error) if error.status == Some(401) => return Err(error),
                Err(error) => (Vec::new(), Some(error.message)),
            };
            let points = sum_points(&grants);
            if points > 0 {
                set_unconfirmed(binding, today, false);
                return Ok(ClaimSubmit::Done(
                    build_report(
                        "claimed",
                        points,
                        false,
                        format!("今日积分 +{points}"),
                        grants,
                        settings,
                        error,
                    ),
                    "claimed",
                ));
            }
            set_unconfirmed(binding, today, true);
            return Ok(ClaimSubmit::Done(
                build_report(
                    "inactive",
                    0,
                    false,
                    "每日积分领取请求未取得确认结果，请稍后重新查询确认（未重复提交）".into(),
                    grants,
                    settings,
                    error,
                ),
                "confirming",
            ));
        }
    };

    if is_auth_reply(&reply) {
        return Err(errors::upstream(
            reply.status,
            &reply.value,
            &[credential.token.as_str()],
        ));
    }

    let code = errors::code(&reply.value);
    if (200..300).contains(&reply.status) && code == Some(0) {
        let data = reply
            .value
            .get("data")
            .filter(|value| value.is_object())
            .unwrap_or(&reply.value);
        let status = data["status"].as_str().unwrap_or("");
        let granted = util::integer(&data["granted_points"]).filter(|points| *points > 0);
        if status == "claimed" {
            if let Some(points) = granted {
                set_unconfirmed(binding, today, false);
                return Ok(ClaimSubmit::Done(
                    build_report(
                        "claimed",
                        points,
                        false,
                        format!("今日积分 +{points}"),
                        Vec::new(),
                        settings,
                        None,
                    ),
                    "claimed",
                ));
            }
        }
        // 响应结构不完整时回查账单，不凭空谎报成功
        let (grants, error) = match bills(credential, today) {
            Ok(values) => (values, None),
            Err(error) if error.status == Some(401) => return Err(error),
            Err(error) => (Vec::new(), Some(error.message)),
        };
        let points = sum_points(&grants);
        if points > 0 {
            set_unconfirmed(binding, today, false);
            return Ok(ClaimSubmit::Done(
                build_report(
                    "claimed",
                    points,
                    false,
                    format!("今日积分 +{points}"),
                    grants,
                    settings,
                    error,
                ),
                "claimed",
            ));
        }
        set_unconfirmed(binding, today, true);
        return Ok(ClaimSubmit::Done(
            build_report(
                "inactive",
                0,
                false,
                "每日积分领取结果未确认，请稍后重新查询确认".into(),
                grants,
                settings,
                error,
            ),
            "confirming",
        ));
    }

    if let Some(retry) = classify_submit_code(code) {
        return Ok(retry);
    }

    match code {
        Some(1_000_204) => {
            set_unconfirmed(binding, today, false);
            let (grants, error) = match bills(credential, today) {
                Ok(values) => (values, None),
                Err(error) if error.status == Some(401) => return Err(error),
                Err(error) => (Vec::new(), Some(error.message)),
            };
            let points = sum_points(&grants);
            let message = if points > 0 {
                format!("今日积分 +{points}")
            } else {
                "今日每日积分已领取".into()
            };
            Ok(ClaimSubmit::Done(
                build_report("done", points, true, message, grants, settings, error),
                "done",
            ))
        }
        Some(1_000_202) => Ok(ClaimSubmit::Done(
            build_report(
                "captcha",
                0,
                false,
                "小浣熊验证服务暂不可用，请稍后重试".into(),
                Vec::new(),
                settings,
                None,
            ),
            "captcha",
        )),
        Some(1_000_205) => {
            let (grants, error) = match bills(credential, today) {
                Ok(values) => (values, None),
                Err(error) if error.status == Some(401) => return Err(error),
                Err(error) => (Vec::new(), Some(error.message)),
            };
            let points = sum_points(&grants);
            if points > 0 {
                set_unconfirmed(binding, today, false);
                return Ok(ClaimSubmit::Done(
                    build_report(
                        "claimed",
                        points,
                        false,
                        format!("今日积分 +{points}"),
                        grants,
                        settings,
                        error,
                    ),
                    "claimed",
                ));
            }
            set_unconfirmed(binding, today, true);
            Ok(ClaimSubmit::Done(
                build_report(
                    "inactive",
                    0,
                    false,
                    "每日积分领取处理中，请稍后重新查询确认".into(),
                    grants,
                    settings,
                    error,
                ),
                "confirming",
            ))
        }
        _ => {
            let upstream = network::reply_error(&reply, &[credential.token.as_str()]);
            Ok(ClaimSubmit::Done(
                build_report(
                    "failed",
                    0,
                    false,
                    format!("每日积分领取失败：{}", upstream.message),
                    Vec::new(),
                    settings,
                    None,
                ),
                "failed",
            ))
        }
    }
}

trait ClaimRuntime {
    type Lock;

    fn now(&mut self) -> i64;
    fn acquire_captcha(&mut self, wait_for_client: bool, deadline: i64) -> Result<String>;
    fn lock_account(&mut self) -> Result<Self::Lock>;
    fn completed_today(&mut self, lock: &Self::Lock) -> Result<Option<Value>>;
    fn submit_claim(
        &mut self,
        lock: &Self::Lock,
        claim_token: &str,
        captcha_param: &str,
    ) -> Result<ClaimSubmit>;
    fn refresh_prepare(&mut self, lock: &Self::Lock) -> Result<PrepareOutcome>;
    fn fetch_bills(&mut self, lock: &Self::Lock) -> Result<Vec<Value>>;
    fn clear_unconfirmed(&mut self);
    fn check_lock_snapshot(&mut self, lock: &Self::Lock) -> Result<()>;
    fn persist_report(
        &mut self,
        lock: &Self::Lock,
        ledger_status: &'static str,
        report: &mut Value,
    ) -> Result<()>;
}

fn token_expired_fallback<R: ClaimRuntime>(
    runtime: &mut R,
    lock: &R::Lock,
    settings: &Value,
    fallback_outcome: &'static str,
    fallback_status: &'static str,
    fallback_message: String,
) -> Result<(Value, &'static str)> {
    let (grants, error) = match runtime.fetch_bills(lock) {
        Ok(values) => (values, None),
        Err(error) if error.status == Some(401) => return Err(error),
        Err(error) => (Vec::new(), Some(error.message)),
    };
    let points = sum_points(&grants);
    if points > 0 {
        runtime.clear_unconfirmed();
        return Ok((
            build_report(
                "claimed",
                points,
                false,
                format!("今日积分 +{points}"),
                grants,
                settings,
                error,
            ),
            "claimed",
        ));
    }
    Ok((
        build_report(
            fallback_outcome,
            0,
            false,
            fallback_message,
            grants,
            settings,
            error,
        ),
        fallback_status,
    ))
}

fn drive_claim_attempts<R: ClaimRuntime>(
    runtime: &mut R,
    manual: bool,
    deadline: i64,
    mut claim_token: String,
    settings: &Value,
) -> Result<Value> {
    let mut captcha_retries: usize = 0;
    let mut token_refreshes: usize = 0;

    for total_attempt in 0..MAX_TOTAL_SUBMIT_ATTEMPTS {
        let wait_for_client = manual || total_attempt > 0;
        let captcha_param = match runtime.acquire_captcha(wait_for_client, deadline) {
            Ok(param) => param,
            Err(error) if error.status == Some(428) => {
                let lock = runtime.lock_account()?;
                let mut report = build_report(
                    "captcha",
                    0,
                    false,
                    error.message,
                    Vec::new(),
                    settings,
                    None,
                );
                runtime.persist_report(&lock, "captcha", &mut report)?;
                return Ok(report);
            }
            Err(error) => return Err(error),
        };

        let lock = runtime.lock_account()?;
        if let Some(report) = runtime.completed_today(&lock)? {
            return Ok(report);
        }

        match runtime.submit_claim(&lock, &claim_token, &captcha_param)? {
            ClaimSubmit::Done(mut report, ledger_status) => {
                runtime.persist_report(&lock, ledger_status, &mut report)?;
                return Ok(report);
            }
            ClaimSubmit::CaptchaRetry => {
                if captcha_retries + 1 < MAX_CAPTCHA_ATTEMPTS
                    && total_attempt + 1 < MAX_TOTAL_SUBMIT_ATTEMPTS
                    && deadline.saturating_sub(runtime.now()) >= MIN_CAPTCHA_RETRY_REMAINING_MS
                {
                    captcha_retries += 1;
                    drop(lock);
                    continue;
                }
                let mut report = build_report(
                    "captcha",
                    0,
                    false,
                    "人机验证未通过，请重新签到并完成验证".into(),
                    Vec::new(),
                    settings,
                    None,
                );
                runtime.persist_report(&lock, "captcha", &mut report)?;
                return Ok(report);
            }
            ClaimSubmit::TokenExpired => {
                let can_refresh = token_refreshes < MAX_TOKEN_REFRESH_ATTEMPTS
                    && total_attempt + 1 < MAX_TOTAL_SUBMIT_ATTEMPTS
                    && deadline.saturating_sub(runtime.now()) >= MIN_TOKEN_REFRESH_REMAINING_MS;
                if can_refresh {
                    match runtime.refresh_prepare(&lock) {
                        Ok(PrepareOutcome::Token {
                            claim_token: next_token,
                            ..
                        }) => {
                            runtime.check_lock_snapshot(&lock)?;
                            claim_token = next_token;
                            token_refreshes += 1;
                            drop(lock);
                            continue;
                        }
                        Ok(PrepareOutcome::Done(mut report, "done")) => {
                            runtime.persist_report(&lock, "done", &mut report)?;
                            return Ok(report);
                        }
                        Ok(PrepareOutcome::Done(report, ledger_status)) => {
                            let message = report["message"]
                                .as_str()
                                .unwrap_or("本次领取凭证已失效，请重新签到")
                                .to_string();
                            let outcome = if ledger_status == "failed" {
                                "failed"
                            } else {
                                "captcha"
                            };
                            let (mut final_report, final_status) = token_expired_fallback(
                                runtime,
                                &lock,
                                settings,
                                outcome,
                                ledger_status,
                                message,
                            )?;
                            runtime.persist_report(&lock, final_status, &mut final_report)?;
                            return Ok(final_report);
                        }
                        Err(error) if error.status == Some(401) => return Err(error),
                        Err(_) => {
                            let (mut report, ledger_status) = token_expired_fallback(
                                runtime,
                                &lock,
                                settings,
                                "captcha",
                                "captcha",
                                "本次领取凭证已失效，请重新签到".into(),
                            )?;
                            runtime.persist_report(&lock, ledger_status, &mut report)?;
                            return Ok(report);
                        }
                    }
                }
                let (mut report, ledger_status) = token_expired_fallback(
                    runtime,
                    &lock,
                    settings,
                    "captcha",
                    "captcha",
                    "本次领取凭证已失效，请重新签到".into(),
                )?;
                runtime.persist_report(&lock, ledger_status, &mut report)?;
                return Ok(report);
            }
        }
    }

    Err(Error::http(428, "人机验证未通过，请重新签到并完成验证"))
}

struct LockedAccount {
    _guard: AccountLock,
    session: session::Session,
}

struct LiveClaimRuntime<'a> {
    initial: &'a session::Session,
    binding: &'a str,
    today: &'a str,
    plan_id: &'a str,
    plan_name: &'a str,
    settings: &'a Value,
}

impl ClaimRuntime for LiveClaimRuntime<'_> {
    type Lock = LockedAccount;

    fn now(&mut self) -> i64 {
        sdk::now()
    }

    fn acquire_captcha(&mut self, wait_for_client: bool, deadline: i64) -> Result<String> {
        verification::prepare(self.plan_id, self.plan_name, wait_for_client, deadline)
    }

    fn lock_account(&mut self) -> Result<Self::Lock> {
        let guard = AccountLock::acquire()?;
        let latest = session::ensure_locked(&guard)?;
        check_identity(&latest, self.initial)?;
        ledger::check_snapshot(&latest)?;
        Ok(LockedAccount {
            _guard: guard,
            session: latest,
        })
    }

    fn completed_today(&mut self, _lock: &Self::Lock) -> Result<Option<Value>> {
        let old = ledger::scoped("dailyCheckin", self.binding)?;
        if old["completed"] == true
            && old["at"].as_i64().is_some_and(|at| util::day(at) == self.today)
            && old["report"].is_object()
        {
            let mut report = old["report"].clone();
            report["alreadyCompleted"] = json!(true);
            report["success"] = json!(false);
            report["outcome"] = json!("done");
            return Ok(Some(report));
        }
        Ok(None)
    }

    fn submit_claim(
        &mut self,
        lock: &Self::Lock,
        claim_token: &str,
        captcha_param: &str,
    ) -> Result<ClaimSubmit> {
        submit_daily_claim(
            &lock.session.credential,
            self.binding,
            self.today,
            claim_token,
            captcha_param,
            self.settings,
        )
    }

    fn refresh_prepare(&mut self, lock: &Self::Lock) -> Result<PrepareOutcome> {
        prepare_claim_token(
            &lock.session.credential,
            self.binding,
            self.today,
            self.settings,
            &self.settings["daily_point_claim"],
        )
    }

    fn fetch_bills(&mut self, lock: &Self::Lock) -> Result<Vec<Value>> {
        bills(&lock.session.credential, self.today)
    }

    fn clear_unconfirmed(&mut self) {
        set_unconfirmed(self.binding, self.today, false);
    }

    fn check_lock_snapshot(&mut self, lock: &Self::Lock) -> Result<()> {
        ledger::check_snapshot(&lock.session)
    }

    fn persist_report(
        &mut self,
        lock: &Self::Lock,
        ledger_status: &'static str,
        report: &mut Value,
    ) -> Result<()> {
        ledger::check_snapshot(&lock.session)?;
        save_daily_ledger(self.binding, ledger_status, report);
        ledger::check_binding(self.binding)
    }
}

pub fn claim(manual: bool) -> Result<Value> {
    let deadline = sdk::now().saturating_add(CHECKIN_BUDGET_MS);
    let initial = session::ensure(false)?;
    let binding = ledger::binding_of(&initial.record);
    let today = util::day(sdk::now());

    // 阶段 1：持锁检查本地台账、账单与 setting_info，并按需获取 claim_token
    let (claim_token, expected_points, settings) = {
        let lock = AccountLock::acquire()?;
        let current = session::ensure_locked(&lock)?;
        check_identity(&current, &initial)?;
        let result = preflight_locked(&current, &binding, &today)?;
        ledger::check_snapshot(&current)?;
        match result {
            Preflight::Done(mut report, ledger_status) => {
                save_daily_ledger(&binding, ledger_status, &mut report);
                ledger::check_binding(&binding)?;
                return Ok(report);
            }
            Preflight::Ready {
                claim_token,
                expected_points,
                settings,
            } => (claim_token, expected_points, settings),
        }
    };

    // 阶段 2 & 3：阿里云 V2 无痕验证首次可能返回 1000201（要求二次滑块/拼图），
    // 或在多轮交互后返回 1000203 / 1000207（claim_token 失效，须在锁内重新 prepare 刷新）。
    // 发起新一轮人机验证前必须释放账号锁，避免长时间占锁。
    let plan_id = format!("daily_claim:{today}");
    let plan_name = expected_points
        .map(|points| format!("每日积分（+{points} 积分）"))
        .unwrap_or_else(|| "每日积分领取".into());

    let mut runtime = LiveClaimRuntime {
        initial: &initial,
        binding: &binding,
        today: &today,
        plan_id: &plan_id,
        plan_name: &plan_name,
        settings: &settings,
    };
    drive_claim_attempts(&mut runtime, manual, deadline, claim_token, &settings)
}

#[cfg(test)]
#[path = "checkin_tests.rs"]
mod tests;
