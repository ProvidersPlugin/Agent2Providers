//! Loomy 2.0 每日手动签到：先读 Workspace 积分汇总核对 dailyCheckIn.status，
//! 仅在 status == "available" 时带北京时间 businessDate 提交 daily-check-in，绝不盲发、绝不假报成功。

use agent2api_wasm_sdk::{self as sdk, json, AccountLock, Result, Value};
use chrono::NaiveDate;

use super::{
    account, balance,
    client::{self, WorkspaceError},
};

const FIRST_LOGIN_PATH: &str = "/api/workspace/points/first-login";
const DAILY_CHECK_IN_PATH: &str = "/api/workspace/points/daily-check-in";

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

fn read_summary_with_init<FRead, FInit>(
    fetch_summary: &mut FRead,
    init_first_login: &mut FInit,
) -> std::result::Result<Value, WorkspaceError>
where
    FRead: FnMut() -> std::result::Result<Value, WorkspaceError>,
    FInit: FnMut() -> std::result::Result<Value, WorkspaceError>,
{
    let summary = fetch_summary()?;
    if balance::has_workspace_fields(&summary) {
        return Ok(summary);
    }
    // 极少数未建档新号：先幂等初始化 Workspace 积分档案再重读一次状态。
    match init_first_login() {
        Ok(_) => {}
        Err(WorkspaceError::Auth(error)) => return Err(WorkspaceError::Auth(error)),
        Err(WorkspaceError::Disabled(error)) => return Err(WorkspaceError::Disabled(error)),
        Err(WorkspaceError::Precondition(error)) => {
            return Err(WorkspaceError::Precondition(error))
        }
        Err(_) => {}
    }
    fetch_summary()
}

fn run_checkin<FRead, FInit, FSubmit, FNow>(
    mut fetch_summary: FRead,
    mut init_first_login: FInit,
    mut submit_checkin: FSubmit,
    mut now_ms: FNow,
) -> Result<Value>
where
    FRead: FnMut() -> std::result::Result<Value, WorkspaceError>,
    FInit: FnMut() -> std::result::Result<Value, WorkspaceError>,
    FSubmit: FnMut(&str) -> std::result::Result<Value, WorkspaceError>,
    FNow: FnMut() -> i64,
{
    for attempt in 0..2 {
        let summary = match read_summary_with_init(&mut fetch_summary, &mut init_first_login) {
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

        let Some(checkin) = summary.get("dailyCheckIn").filter(|value| value.is_object()) else {
            return Ok(report(
                "inactive",
                None,
                "上游未返回每日签到状态".to_string(),
            ));
        };
        let status = checkin["status"].as_str().map(str::trim).unwrap_or("");
        match status {
            "claimed" => {
                let daily = balance::number(&summary, "daily")
                    .or_else(|| balance::number(&summary, "dailyBalance"));
                let message = match daily {
                    Some(value) => {
                        format!("今日已领取每日赠送积分（当前每日余额 {}）", format_points(value))
                    }
                    None => "今日已领取每日赠送积分".to_string(),
                };
                return Ok(report("done", None, message));
            }
            "inactive" => {
                return Ok(report(
                    "inactive",
                    None,
                    "今日每日签到活动未开启".to_string(),
                ));
            }
            "available" => {}
            other => {
                let label = if other.is_empty() { "未返回" } else { other };
                return Ok(report(
                    "ineligible",
                    None,
                    format!("当前每日签到状态不可领取（{label}）"),
                ));
            }
        }

        let business_date = checkin["businessDate"]
            .as_str()
            .map(str::trim)
            .filter(|value| valid_business_date(value))
            .map(str::to_string)
            .unwrap_or_else(|| beijing_date(now_ms()));
        if !valid_business_date(&business_date) {
            return Ok(report(
                "failed",
                None,
                "无法确定有效的每日签到业务日期".to_string(),
            ));
        }

        match submit_checkin(&business_date) {
            Ok(data) => {
                let after_ci = data.get("dailyCheckIn").filter(|value| value.is_object());
                let confirmed = after_ci.is_some_and(|item| {
                    item["status"].as_str().map(str::trim) == Some("claimed")
                        && item["businessDate"].as_str().map(str::trim)
                            == Some(business_date.as_str())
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
                    .or_else(|| balance::number(checkin, "amount"))
                    .filter(|value| *value > 0.0);
                let credit = amount.map(format_points);

                // 领取已确认后尽力回读一次最新每日余额用于提示；回读失败绝不推翻已成功的领取结果。
                let daily_after = match fetch_summary() {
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
                return Ok(report("claimed", credit, message));
            }
            Err(WorkspaceError::Auth(error))
            | Err(WorkspaceError::Disabled(error))
            | Err(WorkspaceError::Precondition(error)) => {
                return Err(error);
            }
            Err(WorkspaceError::Business { code, message, .. }) => {
                let normalized = code.trim().to_ascii_uppercase();
                if normalized == "DAILY_CHECK_IN_DATE_CHANGED" && attempt == 0 {
                    continue;
                }
                if normalized == "FREE_REWARD_VERIFICATION_REQUIRED" {
                    return Ok(report(
                        "captcha",
                        None,
                        "今日签到需要安全验证，请在 Loomy 官方客户端内手动领取".to_string(),
                    ));
                }
                if normalized == "FREE_REWARD_REJECTED" {
                    let text = if message.is_empty() {
                        "当前账号暂不满足每日积分领取条件".to_string()
                    } else {
                        message
                    };
                    return Ok(report("ineligible", None, text));
                }
                let detail = if !message.is_empty() {
                    message
                } else if !code.is_empty() {
                    code
                } else {
                    "上游未确认领取结果".to_string()
                };
                return Ok(report(
                    "failed",
                    None,
                    format!("每日赠送积分领取失败：{detail}"),
                ));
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

    Ok(report(
        "failed",
        None,
        "每日签到业务日期连续变化，请稍后重试".to_string(),
    ))
}

pub fn claim() -> Result<Value> {
    let before_lock = account::current()?;
    let _lock = AccountLock::acquire()?;
    account::ensure_current(&before_lock)?;
    let record = account::current()?;
    let session = account::token(&record["secret"])?;
    run_checkin(
        || balance::read_workspace_summary(&record),
        || {
            account::ensure_current(&record).map_err(WorkspaceError::Precondition)?;
            let data = client::workspace_request(
                "POST",
                FIRST_LOGIN_PATH,
                &session,
                Some(&json!({})),
                "每日积分档案初始化",
            )?;
            account::ensure_current(&record).map_err(WorkspaceError::Precondition)?;
            Ok(data)
        },
        |business_date| {
            account::ensure_current(&record).map_err(WorkspaceError::Precondition)?;
            let data = client::workspace_request(
                "POST",
                DAILY_CHECK_IN_PATH,
                &session,
                Some(&json!({ "businessDate": business_date })),
                "每日积分签到",
            )?;
            account::ensure_current(&record).map_err(WorkspaceError::Precondition)?;
            Ok(data)
        },
        sdk::now,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent2api_wasm_sdk::Error;

    #[test]
    fn beijing_date_handles_utc_boundary_and_year_rollover() {
        let before_midnight = chrono::DateTime::parse_from_rfc3339("2026-12-31T15:59:59Z")
            .unwrap()
            .timestamp_millis();
        let after_midnight = chrono::DateTime::parse_from_rfc3339("2026-12-31T16:00:00Z")
            .unwrap()
            .timestamp_millis();
        assert_eq!(beijing_date(before_midnight), "2026-12-31");
        assert_eq!(beijing_date(after_midnight), "2027-01-01");
    }

    #[test]
    fn already_claimed_inactive_and_unknown_never_post_checkin() {
        for (status, expected_outcome) in [
            ("claimed", "done"),
            ("inactive", "inactive"),
            ("paused", "ineligible"),
        ] {
            let mut submits = 0;
            let result = run_checkin(
                || {
                    Ok(json!({
                        "permanent": 1443,
                        "daily": 5000,
                        "dailyCheckIn": { "status": status, "amount": 5000, "businessDate": "2026-12-27" }
                    }))
                },
                || unreachable!("initialized account must not call first-login"),
                |_| {
                    submits += 1;
                    Ok(json!({}))
                },
                || 1_798_358_400_000,
            )
            .unwrap();
            assert_eq!(submits, 0, "status={status} should not submit checkin");
            assert_eq!(result["outcome"], expected_outcome);
            assert!(result["credit"].is_null());
        }
    }

    #[test]
    fn available_submits_business_date_and_returns_claimed_with_credit() {
        let mut reads = 0;
        let mut submitted_date = String::new();
        let result = run_checkin(
            || {
                reads += 1;
                if reads == 1 {
                    Ok(json!({
                        "permanent": 1443,
                        "daily": 0,
                        "dailyCheckIn": { "status": "available", "amount": 5000, "businessDate": "2026-12-27" }
                    }))
                } else {
                    Ok(json!({
                        "permanent": 1443,
                        "daily": 5000,
                        "dailyCheckIn": { "status": "claimed", "amount": 5000, "businessDate": "2026-12-27" }
                    }))
                }
            },
            || unreachable!(),
            |date| {
                submitted_date = date.to_string();
                Ok(json!({
                    "dailyCheckIn": { "status": "claimed", "amount": 5000, "businessDate": date }
                }))
            },
            || 1_798_358_400_000,
        )
        .unwrap();
        assert_eq!(submitted_date, "2026-12-27");
        assert_eq!(reads, 2);
        assert_eq!(result["outcome"], "claimed");
        assert_eq!(result["credit"], "5000");
        assert!(result["message"].as_str().unwrap().contains("当前每日余额 5000"));
    }

    #[test]
    fn date_changed_refreshes_summary_and_retries_once() {
        let mut reads = 0;
        let mut submitted = Vec::new();
        let result = run_checkin(
            || {
                reads += 1;
                let date = if reads == 1 { "2026-12-26" } else { "2026-12-27" };
                let status = if reads <= 2 { "available" } else { "claimed" };
                let daily = if reads <= 2 { 0 } else { 5000 };
                Ok(json!({
                    "permanent": 1000,
                    "daily": daily,
                    "dailyCheckIn": { "status": status, "amount": 5000, "businessDate": date }
                }))
            },
            || unreachable!(),
            |date| {
                submitted.push(date.to_string());
                if submitted.len() == 1 {
                    Err(WorkspaceError::Business {
                        status: 409,
                        code: "DAILY_CHECK_IN_DATE_CHANGED".into(),
                        message: "date changed".into(),
                    })
                } else {
                    Ok(json!({
                        "dailyCheckIn": { "status": "claimed", "amount": 5000, "businessDate": date }
                    }))
                }
            },
            || 1_798_358_400_000,
        )
        .unwrap();
        assert_eq!(submitted, vec!["2026-12-26", "2026-12-27"]);
        assert_eq!(result["outcome"], "claimed");
        assert_eq!(result["credit"], "5000");
    }

    #[test]
    fn maps_captcha_rejected_and_unconfirmed_without_false_positive() {
        let captcha = run_checkin(
            || {
                Ok(json!({
                    "permanent": 1000,
                    "daily": 0,
                    "dailyCheckIn": { "status": "available", "amount": 5000, "businessDate": "2026-12-27" }
                }))
            },
            || unreachable!(),
            |_| {
                Err(WorkspaceError::Business {
                    status: 403,
                    code: "FREE_REWARD_VERIFICATION_REQUIRED".into(),
                    message: "captcha".into(),
                })
            },
            || 1_798_358_400_000,
        )
        .unwrap();
        assert_eq!(captcha["outcome"], "captcha");

        let rejected = run_checkin(
            || {
                Ok(json!({
                    "permanent": 1000,
                    "daily": 0,
                    "dailyCheckIn": { "status": "available", "amount": 5000, "businessDate": "2026-12-27" }
                }))
            },
            || unreachable!(),
            |_| {
                Err(WorkspaceError::Business {
                    status: 403,
                    code: "FREE_REWARD_REJECTED".into(),
                    message: "风控限制".into(),
                })
            },
            || 1_798_358_400_000,
        )
        .unwrap();
        assert_eq!(rejected["outcome"], "ineligible");
        assert_eq!(rejected["message"], "风控限制");

        // 响应日期与提交日期不一致时绝不报成功。
        let mismatched = run_checkin(
            || {
                Ok(json!({
                    "permanent": 1000,
                    "daily": 0,
                    "dailyCheckIn": { "status": "available", "amount": 5000, "businessDate": "2026-12-27" }
                }))
            },
            || unreachable!(),
            |_| {
                Ok(json!({
                    "dailyCheckIn": { "status": "claimed", "amount": 5000, "businessDate": "2026-12-26" }
                }))
            },
            || 1_798_358_400_000,
        )
        .unwrap();
        assert_eq!(mismatched["outcome"], "failed");
    }

    #[test]
    fn empty_profile_calls_first_login_once_before_reading_summary() {
        let mut reads = 0;
        let mut inits = 0;
        let result = run_checkin(
            || {
                reads += 1;
                if reads == 1 {
                    Ok(json!({}))
                } else {
                    Ok(json!({
                        "permanent": 5000,
                        "daily": 5000,
                        "dailyCheckIn": { "status": "claimed", "amount": 5000, "businessDate": "2026-12-27" }
                    }))
                }
            },
            || {
                inits += 1;
                Ok(json!({}))
            },
            |_| unreachable!(),
            || 1_798_358_400_000,
        )
        .unwrap();
        assert_eq!(inits, 1);
        assert_eq!(reads, 2);
        assert_eq!(result["outcome"], "done");
    }

    #[test]
    fn auth_error_propagates_to_host_for_relogin() {
        let err = run_checkin(
            || Err(WorkspaceError::Auth(Error::http(401, "expired").with_code("loomy_authentication"))),
            || unreachable!(),
            |_| unreachable!(),
            || 1_798_358_400_000,
        )
        .unwrap_err();
        assert_eq!(err.status, Some(401));
        assert_eq!(err.code.as_deref(), Some("loomy_authentication"));
    }
}
