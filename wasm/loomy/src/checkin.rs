//! Loomy 2.0 每日签到：先读 Workspace 积分汇总核对 dailyCheckIn.status，
//! 仅在 status == "available" 时带北京时间 businessDate 提交 daily-check-in；
//! 若上游要求安全验证（FREE_REWARD_VERIFICATION_REQUIRED），释放账号锁后走宿主
//! verification.claim.v1（geetest4）完成验证，提交 verify 并附带 X-Loomy-Reward-Verification 重试。

use agent2api_wasm_sdk::{self as sdk, json, AccountLock, Result, Value};
use chrono::NaiveDate;

use super::{
    account, balance,
    client::{self, WorkspaceError},
    verification::{self, Geetest4Proof},
};

const FIRST_LOGIN_PATH: &str = "/api/workspace/points/first-login";
const DAILY_CHECK_IN_PATH: &str = "/api/workspace/points/daily-check-in";
const REWARD_VERIFY_PATH: &str = "/api/workspace/points/reward-verification/verify";
const REWARD_VERIFICATION_HEADER: &str = "X-Loomy-Reward-Verification";
const CHECKIN_BUDGET_MS: i64 = 110_000;
const MAX_VERIFICATION_ATTEMPTS: usize = 2;
const MIN_VERIFICATION_RETRY_REMAINING_MS: i64 = 30_000;

#[derive(Clone, Debug, PartialEq, Eq)]
struct VerificationChallenge {
    verification_id: String,
    captcha_id: String,
}

fn beijing_date(now_ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(now_ms + 8 * 3_600_000)
        .map(|dt| dt.format("%Y-%m-%d").to_string())
        .unwrap_or_default()
}

fn valid_business_date(value: &str) -> bool {
    let trimmed = value.trim();
    trimmed.len() == 10 && NaiveDate::parse_from_str(trimmed, "%Y-%m-%d").is_ok()
}

fn format_points(value: f64) -> String {
    if value.is_finite() && value.fract() == 0.0 && value >= 0.0 && value <= i64::MAX as f64 {
        (value as i64).to_string()
    } else {
        value.to_string()
    }
}

fn report(outcome: &str, credit: Option<String>, message: String) -> Value {
    json!({
        "outcome": outcome,
        "credit": credit,
        "streak": null,
        "message": message
    })
}

fn extract_field(payload: &Value, keys: &[&str]) -> String {
    for prefix in ["", "/data", "/details"] {
        for key in keys {
            let pointer = format!("{prefix}/{key}");
            if let Some(value) = payload
                .pointer(&pointer)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty() && !value.chars().any(char::is_control))
            {
                return value.to_string();
            }
        }
    }
    String::new()
}

fn extract_verification_challenge(payload: &Value) -> Option<VerificationChallenge> {
    let verification_id = extract_field(payload, &["verificationId"]);
    let captcha_id = extract_field(payload, &["captchaId"]);
    if verification_id.is_empty()
        || verification_id.len() > 256
        || !verification::valid_captcha_id(&captcha_id)
    {
        return None;
    }
    Some(VerificationChallenge {
        verification_id,
        captcha_id,
    })
}

fn done_report(summary: &Value) -> Value {
    let daily = balance::number(summary, "daily").or_else(|| balance::number(summary, "dailyBalance"));
    let message = match daily {
        Some(value) => format!("今日已领取每日赠送积分（当前每日余额 {}）", format_points(value)),
        None => "今日已领取每日赠送积分".to_string(),
    };
    report("done", None, message)
}

fn evaluate_summary_state(summary: &Value) -> std::result::Result<&Value, Value> {
    let Some(checkin) = summary.get("dailyCheckIn").filter(|value| value.is_object()) else {
        return Err(report(
            "inactive",
            None,
            "上游未返回每日签到状态".to_string(),
        ));
    };
    let status = checkin["status"].as_str().map(str::trim).unwrap_or("");
    match status {
        "claimed" => Err(done_report(summary)),
        "inactive" => Err(report(
            "inactive",
            None,
            "今日每日签到活动未开启".to_string(),
        )),
        "available" => Ok(checkin),
        other => {
            let label = if other.is_empty() { "未返回" } else { other };
            Err(report(
                "ineligible",
                None,
                format!("当前每日签到状态不可领取（{label}）"),
            ))
        }
    }
}

trait CheckinRuntime {
    type Lock;

    fn now(&mut self) -> i64;
    fn lock_account(&mut self) -> Result<Self::Lock>;
    fn fetch_summary(&mut self, lock: &Self::Lock) -> std::result::Result<Value, WorkspaceError>;
    fn init_first_login(&mut self, lock: &Self::Lock) -> std::result::Result<Value, WorkspaceError>;
    fn submit_checkin(
        &mut self,
        lock: &Self::Lock,
        business_date: &str,
        verification_id: Option<&str>,
    ) -> std::result::Result<Value, WorkspaceError>;
    fn acquire_verification(
        &mut self,
        plan_id: &str,
        plan_name: &str,
        captcha_id: &str,
        manual: bool,
        deadline: i64,
    ) -> Result<Geetest4Proof>;
    fn submit_verification(
        &mut self,
        lock: &Self::Lock,
        verification_id: &str,
        proof: &Geetest4Proof,
    ) -> std::result::Result<Value, WorkspaceError>;
}

fn read_summary_with_init<R: CheckinRuntime>(
    runtime: &mut R,
    lock: &R::Lock,
) -> std::result::Result<Value, WorkspaceError> {
    let summary = runtime.fetch_summary(lock)?;
    if balance::has_workspace_fields(&summary) {
        return Ok(summary);
    }
    // 极少数未建档新号：先幂等初始化 Workspace 积分档案再重读一次状态。
    match runtime.init_first_login(lock) {
        Ok(_) => {}
        Err(WorkspaceError::Auth(error)) => return Err(WorkspaceError::Auth(error)),
        Err(WorkspaceError::Disabled(error)) => return Err(WorkspaceError::Disabled(error)),
        Err(WorkspaceError::Precondition(error)) => {
            return Err(WorkspaceError::Precondition(error))
        }
        Err(_) => {}
    }
    runtime.fetch_summary(lock)
}

fn finish_claimed<R: CheckinRuntime>(
    runtime: &mut R,
    lock: &R::Lock,
    data: &Value,
    business_date: &str,
    expected_amount: Option<f64>,
) -> Result<Value> {
    let after_ci = data.get("dailyCheckIn").filter(|value| value.is_object());
    let confirmed = after_ci.is_some_and(|item| {
        item["status"].as_str().map(str::trim) == Some("claimed")
            && item["businessDate"].as_str().map(str::trim) == Some(business_date)
    });
    if !confirmed {
        return Ok(report(
            "failed",
            None,
            "每日签到结果暂未确认，请刷新积分核对".to_string(),
        ));
    }
    let amount = after_ci
        .and_then(|item| balance::number(item, "amount"))
        .or(expected_amount)
        .filter(|value| *value > 0.0);
    let credit = amount.map(format_points);

    // 领取已确认后尽力回读一次最新每日余额用于提示；回读失败绝不推翻已成功的领取结果。
    let daily_after = match runtime.fetch_summary(lock) {
        Ok(after_summary) => balance::number(&after_summary, "daily")
            .or_else(|| balance::number(&after_summary, "dailyBalance")),
        Err(WorkspaceError::Auth(error))
        | Err(WorkspaceError::Disabled(error))
        | Err(WorkspaceError::Precondition(error)) => {
            return Err(error);
        }
        Err(_) => None,
    };
    let message = match (&credit, daily_after) {
        (Some(credit), Some(daily)) => format!(
            "每日赠送积分已领取（+{credit}，当前每日余额 {}）",
            format_points(daily)
        ),
        (Some(credit), None) => format!("每日赠送积分已领取（+{credit}）"),
        (None, Some(daily)) => {
            format!("每日赠送积分已领取（当前每日余额 {}）", format_points(daily))
        }
        (None, None) => "每日赠送积分已领取".to_string(),
    };
    Ok(report("claimed", credit, message))
}

fn rejected_report(message: String) -> Value {
    let text = if message.is_empty() {
        "当前账号暂不满足每日积分领取条件".to_string()
    } else {
        message
    };
    report("ineligible", None, text)
}

fn failed_business_report(code: String, message: String) -> Value {
    let detail = if !message.is_empty() {
        message
    } else if !code.is_empty() {
        code
    } else {
        "上游未确认领取结果".to_string()
    };
    report("failed", None, format!("每日赠送积分领取失败：{detail}"))
}

fn captcha_fallback_message(message: String, fallback: &str) -> String {
    if !message.is_empty() {
        message
    } else {
        fallback.to_string()
    }
}

fn run_checkin_flow<R: CheckinRuntime>(
    runtime: &mut R,
    manual: bool,
    deadline: i64,
) -> Result<Value> {
    // 阶段 1：持账号锁读取汇总并首次提交签到；需要安全验证时释放账号锁再进入阶段 2。
    let mut pending: Option<(String, Option<f64>, VerificationChallenge)> = None;
    {
        let lock = runtime.lock_account()?;
        for attempt in 0..2 {
            let summary = match read_summary_with_init(runtime, &lock) {
                Ok(summary) => summary,
                Err(WorkspaceError::Auth(error))
                | Err(WorkspaceError::Disabled(error))
                | Err(WorkspaceError::Precondition(error)) => {
                    return Err(error);
                }
                Err(error) => {
                    return Ok(report(
                        "failed",
                        None,
                        format!("每日签到状态读取失败：{}", error.detail()),
                    ));
                }
            };

            let checkin = match evaluate_summary_state(&summary) {
                Ok(checkin) => checkin,
                Err(done) => return Ok(done),
            };
            let business_date = checkin["businessDate"]
                .as_str()
                .map(str::trim)
                .filter(|value| valid_business_date(value))
                .map(str::to_string)
                .unwrap_or_else(|| beijing_date(runtime.now()));
            if !valid_business_date(&business_date) {
                return Ok(report(
                    "failed",
                    None,
                    "无法确定有效的每日签到业务日期".to_string(),
                ));
            }
            let expected_amount = balance::number(checkin, "amount").filter(|value| *value > 0.0);

            match runtime.submit_checkin(&lock, &business_date, None) {
                Ok(data) => {
                    return finish_claimed(runtime, &lock, &data, &business_date, expected_amount);
                }
                Err(WorkspaceError::Auth(error))
                | Err(WorkspaceError::Disabled(error))
                | Err(WorkspaceError::Precondition(error)) => {
                    return Err(error);
                }
                Err(WorkspaceError::Business {
                    code,
                    message,
                    payload,
                    ..
                }) => {
                    let normalized = code.trim().to_ascii_uppercase();
                    if normalized == "DAILY_CHECK_IN_DATE_CHANGED" && attempt == 0 {
                        continue;
                    }
                    if normalized == "FREE_REWARD_VERIFICATION_REQUIRED" {
                        let Some(challenge) = extract_verification_challenge(&payload) else {
                            return Ok(report(
                                "captcha",
                                None,
                                "今日签到需要安全验证，请打开管理面板手动签到或在 Loomy 官方客户端内领取"
                                    .to_string(),
                            ));
                        };
                        pending = Some((business_date, expected_amount, challenge));
                        break;
                    }
                    if normalized == "FREE_REWARD_REJECTED" {
                        return Ok(rejected_report(message));
                    }
                    return Ok(failed_business_report(code, message));
                }
                Err(error) => {
                    return Ok(report(
                        "failed",
                        None,
                        format!("每日赠送积分领取失败：{}", error.detail()),
                    ));
                }
            }
        }
    }

    let Some((mut business_date, mut expected_amount, mut challenge)) = pending else {
        return Ok(report(
            "failed",
            None,
            "每日签到业务日期连续变化，请稍后重试".to_string(),
        ));
    };

    // 阶段 2：账号锁已释放，最多进行 MAX_VERIFICATION_ATTEMPTS 轮 geetest4 验证与二次签到。
    'rounds: for round in 0..MAX_VERIFICATION_ATTEMPTS {
        let plan_id = format!("daily_checkin:{business_date}");
        let plan_name = expected_amount
            .map(|value| format!("每日积分签到（+{} 积分）", format_points(value)))
            .unwrap_or_else(|| "每日积分签到".to_string());

        let proof = match runtime.acquire_verification(
            &plan_id,
            &plan_name,
            &challenge.captcha_id,
            manual || round > 0,
            deadline,
        ) {
            Ok(proof) => proof,
            Err(error) if error.status == Some(428) => {
                return Ok(report("captcha", None, error.message));
            }
            Err(error) => return Err(error),
        };

        let lock = runtime.lock_account()?;
        match runtime.submit_verification(&lock, &challenge.verification_id, &proof) {
            Ok(_) => {}
            Err(WorkspaceError::Auth(error))
            | Err(WorkspaceError::Disabled(error))
            | Err(WorkspaceError::Precondition(error)) => {
                return Err(error);
            }
            Err(WorkspaceError::Business {
                code,
                message,
                payload,
                ..
            }) => {
                let normalized = code.trim().to_ascii_uppercase();
                if normalized == "FREE_REWARD_VERIFICATION_REQUIRED" {
                    if let Some(next) = extract_verification_challenge(&payload) {
                        if round + 1 < MAX_VERIFICATION_ATTEMPTS
                            && deadline.saturating_sub(runtime.now())
                                >= MIN_VERIFICATION_RETRY_REMAINING_MS
                        {
                            challenge = next;
                            drop(lock);
                            continue 'rounds;
                        }
                    }
                }
                return Ok(report(
                    "captcha",
                    None,
                    captcha_fallback_message(message, "每日签到安全验证未通过，请重新签到"),
                ));
            }
            Err(error) => {
                return Ok(report(
                    "captcha",
                    None,
                    format!("每日签到安全验证提交失败：{}", error.detail()),
                ));
            }
        }

        for date_attempt in 0..2 {
            match runtime.submit_checkin(&lock, &business_date, Some(&challenge.verification_id)) {
                Ok(data) => {
                    return finish_claimed(runtime, &lock, &data, &business_date, expected_amount);
                }
                Err(WorkspaceError::Auth(error))
                | Err(WorkspaceError::Disabled(error))
                | Err(WorkspaceError::Precondition(error)) => {
                    return Err(error);
                }
                Err(WorkspaceError::Business {
                    code,
                    message,
                    payload,
                    ..
                }) => {
                    let normalized = code.trim().to_ascii_uppercase();
                    if normalized == "FREE_REWARD_VERIFICATION_REQUIRED" {
                        if let Some(next) = extract_verification_challenge(&payload) {
                            if round + 1 < MAX_VERIFICATION_ATTEMPTS
                                && deadline.saturating_sub(runtime.now())
                                    >= MIN_VERIFICATION_RETRY_REMAINING_MS
                            {
                                challenge = next;
                                drop(lock);
                                continue 'rounds;
                            }
                        }
                        return Ok(report(
                            "captcha",
                            None,
                            captcha_fallback_message(
                                message,
                                "今日签到仍需安全验证，请重新签到或前往 Loomy 官方客户端领取",
                            ),
                        ));
                    }
                    if normalized == "DAILY_CHECK_IN_DATE_CHANGED" && date_attempt == 0 {
                        let summary = match read_summary_with_init(runtime, &lock) {
                            Ok(summary) => summary,
                            Err(WorkspaceError::Auth(error))
                            | Err(WorkspaceError::Disabled(error))
                            | Err(WorkspaceError::Precondition(error)) => {
                                return Err(error);
                            }
                            Err(error) => {
                                return Ok(report(
                                    "failed",
                                    None,
                                    format!("每日签到状态读取失败：{}", error.detail()),
                                ));
                            }
                        };
                        let checkin = match evaluate_summary_state(&summary) {
                            Ok(checkin) => checkin,
                            Err(done) => return Ok(done),
                        };
                        business_date = checkin["businessDate"]
                            .as_str()
                            .map(str::trim)
                            .filter(|value| valid_business_date(value))
                            .map(str::to_string)
                            .unwrap_or_else(|| beijing_date(runtime.now()));
                        if !valid_business_date(&business_date) {
                            return Ok(report(
                                "failed",
                                None,
                                "无法确定有效的每日签到业务日期".to_string(),
                            ));
                        }
                        expected_amount =
                            balance::number(checkin, "amount").filter(|value| *value > 0.0);
                        continue;
                    }
                    if normalized == "FREE_REWARD_REJECTED" {
                        return Ok(rejected_report(message));
                    }
                    return Ok(failed_business_report(code, message));
                }
                Err(error) => {
                    return Ok(report(
                        "failed",
                        None,
                        format!("每日赠送积分领取失败：{}", error.detail()),
                    ));
                }
            }
        }

        return Ok(report(
            "failed",
            None,
            "每日签到业务日期连续变化，请稍后重试".to_string(),
        ));
    }

    Ok(report(
        "captcha",
        None,
        "今日签到需要安全验证，请重新签到并在弹窗中完成验证".to_string(),
    ))
}

struct LiveCheckinRuntime {
    record: Value,
    session: String,
    initial_lock: Option<AccountLock>,
}

impl CheckinRuntime for LiveCheckinRuntime {
    type Lock = AccountLock;

    fn now(&mut self) -> i64 {
        sdk::now()
    }

    fn lock_account(&mut self) -> Result<Self::Lock> {
        let guard = match self.initial_lock.take() {
            Some(guard) => guard,
            None => AccountLock::acquire()?,
        };
        account::ensure_current(&self.record)?;
        Ok(guard)
    }

    fn fetch_summary(&mut self, _lock: &Self::Lock) -> std::result::Result<Value, WorkspaceError> {
        balance::read_workspace_summary(&self.record)
    }

    fn init_first_login(
        &mut self,
        _lock: &Self::Lock,
    ) -> std::result::Result<Value, WorkspaceError> {
        account::ensure_current(&self.record).map_err(WorkspaceError::Precondition)?;
        let data = client::workspace_request(
            "POST",
            FIRST_LOGIN_PATH,
            &self.session,
            Some(&json!({})),
            "每日积分档案初始化",
        )?;
        account::ensure_current(&self.record).map_err(WorkspaceError::Precondition)?;
        Ok(data)
    }

    fn submit_checkin(
        &mut self,
        _lock: &Self::Lock,
        business_date: &str,
        verification_id: Option<&str>,
    ) -> std::result::Result<Value, WorkspaceError> {
        account::ensure_current(&self.record).map_err(WorkspaceError::Precondition)?;
        let extra_headers =
            verification_id.map(|id| json!({ REWARD_VERIFICATION_HEADER: id }));
        let data = client::workspace_request_with_headers(
            "POST",
            DAILY_CHECK_IN_PATH,
            &self.session,
            extra_headers.as_ref(),
            Some(&json!({ "businessDate": business_date })),
            "每日积分签到",
        )?;
        account::ensure_current(&self.record).map_err(WorkspaceError::Precondition)?;
        Ok(data)
    }

    fn acquire_verification(
        &mut self,
        plan_id: &str,
        plan_name: &str,
        captcha_id: &str,
        manual: bool,
        deadline: i64,
    ) -> Result<Geetest4Proof> {
        verification::prepare(plan_id, plan_name, captcha_id, manual, deadline)
    }

    fn submit_verification(
        &mut self,
        _lock: &Self::Lock,
        verification_id: &str,
        proof: &Geetest4Proof,
    ) -> std::result::Result<Value, WorkspaceError> {
        account::ensure_current(&self.record).map_err(WorkspaceError::Precondition)?;
        let body = json!({
            "verificationId": verification_id,
            "lot_number": proof.lot_number,
            "captcha_output": proof.captcha_output,
            "pass_token": proof.pass_token,
            "gen_time": proof.gen_time
        });
        let data = client::workspace_request_ack(
            "POST",
            REWARD_VERIFY_PATH,
            &self.session,
            None,
            Some(&body),
            "每日签到安全验证提交",
        )?;
        account::ensure_current(&self.record).map_err(WorkspaceError::Precondition)?;
        Ok(data)
    }
}

pub fn claim(manual: bool) -> Result<Value> {
    let deadline = sdk::now().saturating_add(CHECKIN_BUDGET_MS);
    let before_lock = account::current()?;
    let lock = AccountLock::acquire()?;
    account::ensure_current(&before_lock)?;
    let record = account::current()?;
    let session = account::token(&record["secret"])?;
    let mut runtime = LiveCheckinRuntime {
        record,
        session,
        initial_lock: Some(lock),
    };
    run_checkin_flow(&mut runtime, manual, deadline)
}

#[cfg(test)]
#[path = "checkin_tests.rs"]
mod tests;
