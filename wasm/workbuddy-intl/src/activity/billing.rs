//! 国际每日签到状态优先走 /v2 路径（404 回退旧路径），领奖路径带 /v2。
//! 兼容 5.12.5 签到返回的 daily_credit + bonus_credit 与重复签到码 1001；
//! 未查/失败/金额缺失均为 null，不冒充不活动或零到账。
use super::Context;
use crate::{errors, headers, network, session::Session, util};
use agent2api_wasm_sdk::{json, Error, Result, Value};

const STATUS: &str = "/v2/billing/meter/checkin-activity-status";
const LEGACY_STATUS: &str = "/billing/meter/checkin-activity-status";
const CLAIM: &str = "/v2/billing/meter/daily-checkin";
fn shape(reply: network::Reply, current: &Session) -> Value {
    let available = reply.ok() && reply.code() == Some(0) && reply.data().is_object();
    let data = reply.data();
    let unavailable =
        (200..300).contains(&reply.status) && matches!(reply.code(), Some(1003 | 12302));
    let active = if unavailable {
        Some(false)
    } else {
        available.then(|| data["active"].as_bool()).flatten()
    };
    let checked = available
        .then(|| {
            data["today_checked_in"]
                .as_bool()
                .or_else(|| data["todayCheckedIn"].as_bool())
        })
        .flatten();
    let credit = available
        .then(|| {
            util::number(&data["daily_credit"])
                .or_else(|| util::number(&data["dailyCredit"]))
                .filter(|amount| *amount >= 0.0)
        })
        .flatten();
    json!({ "active": active, "todayCheckedIn": checked, "dailyCredit": credit,
        "statusAvailable": available, "code": reply.code(), "status": reply.status,
        "msg": errors::clean(reply.message(), &current.secrets()) })
}
pub fn status_for(current: &Session) -> Result<Value> {
    let origin = current.endpoint()?;
    let mut reply = network::raw_timeout(
        "POST",
        &origin,
        STATUS,
        headers::framework(&current.secret)?,
        Some(&json!({})),
        20_000,
    )?;
    if reply.status == 404 {
        reply = network::raw_timeout(
            "POST",
            &origin,
            LEGACY_STATUS,
            headers::framework(&current.secret)?,
            Some(&json!({})),
            20_000,
        )?;
    }
    if super::authentication(&reply) {
        return Err(errors::upstream(
            reply.status,
            &reply.value,
            &current.secrets(),
        ));
    }
    Ok(shape(reply, current))
}
pub(super) fn status(ctx: &mut Context) -> Result<Value> {
    let mut reply = ctx.call("POST", STATUS, Some(&json!({})))?;
    if reply.status == 404 {
        reply = ctx.call("POST", LEGACY_STATUS, Some(&json!({})))?;
    }
    Ok(shape(reply, &ctx.current))
}
pub(super) fn status_error(error: Error) -> Value {
    json!({ "active": null, "todayCheckedIn": null, "dailyCredit": null, "statusAvailable": false,
        "code": error.upstream_code, "status": error.status, "msg": error.message })
}
fn unknown(message: &str) -> Value {
    json!({ "success": false, "outcome": "unknown", "uncertain": true, "alreadyCompleted": false,
        "code": null, "credit": null, "msg": message })
}
fn remembered(mut result: Value) -> Value {
    if !result.is_object() {
        result = json!({});
    }
    result["success"] = json!(false);
    result["outcome"] = json!("done");
    result["alreadyCompleted"] = json!(true);
    result["msg"] = json!("今日奖励已确认领取，无需重复提交");
    result["credit"] = Value::Null;
    if let Some(fields) = result.as_object_mut() {
        fields.remove("data");
    }
    result
}
fn duplicate(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    !["失败", "未能", "可能", "未签到", "failed", "unable"]
        .iter()
        .any(|part| lower.contains(part))
        && [
            "已领取",
            "已签到",
            "already claimed",
            "already checked in",
            "already checked-in",
        ]
        .iter()
        .any(|part| lower.contains(part))
}
fn is_already_checked_in(status: u16, code: Option<i64>, message: &str) -> bool {
    matches!(status, 200 | 400 | 409) && (code == Some(1001) || duplicate(message))
}
fn claimed_credit(data: &Value) -> Option<f64> {
    let direct = util::number(&data["credit"])
        .or_else(|| util::number(&data["points"]))
        .filter(|amount| *amount >= 0.0);
    if direct.is_some_and(|amount| amount > 0.0) {
        return direct;
    }
    let daily = util::number(&data["daily_credit"])
        .or_else(|| util::number(&data["dailyCredit"]))
        .filter(|amount| *amount >= 0.0);
    let bonus = util::number(&data["bonus_credit"])
        .or_else(|| util::number(&data["bonusCredit"]))
        .filter(|amount| *amount >= 0.0);
    if daily.is_some() || bonus.is_some() {
        return Some(daily.unwrap_or(0.0) + bonus.unwrap_or(0.0));
    }
    direct
}
fn claimed_days(data: &Value) -> Option<i64> {
    util::integer(&data["continuous_days"])
        .or_else(|| util::integer(&data["continuousDays"]))
        .or_else(|| util::integer(&data["cumulative_days"]))
        .or_else(|| util::integer(&data["cumulativeDays"]))
        .or_else(|| util::integer(&data["streak_days"]))
        .or_else(|| util::integer(&data["streakDays"]))
}
pub(super) fn claim(ctx: &mut Context, status: &Value) -> Result<Value> {
    let before = ctx.get("claim")?;
    if before["day"] == ctx.day && before["settled"] == true {
        return Ok(remembered(before["result"].clone()));
    }
    if status["statusAvailable"] == true && status["todayCheckedIn"] == true {
        let mut result = remembered(json!({ "code": status["code"] }));
        if ctx
            .put(
                "claim",
                &json!({ "day": ctx.day, "settled": true, "pending": false, "result": result }),
            )
            .is_err()
        {
            util::warning(&mut result, "官方已确认今日领取，但本地结算台账未保存");
        }
        return Ok(result);
    }
    if before["day"] == ctx.day && before["pending"] == true {
        return Ok(unknown(
            "上一轮领奖结果未确认，未再次提交；请先通过活动状态或官方页面核对",
        ));
    }
    if status["active"] == false {
        return Ok(
            json!({ "success": false, "outcome": "inactive", "credit": null, "code": status["code"],
            "msg": "活动未开启，本轮没有可领取奖励" }),
        );
    }
    if status["statusAvailable"] != true {
        return Ok(unknown("国际活动状态未知，未领取；请查看探测结果"));
    }
    ctx.check()?;
    ctx.put(
        "claim",
        &json!({ "day": ctx.day, "pending": true, "settled": false }),
    )?;
    let reply = match ctx.call("POST", CLAIM, Some(&json!({}))) {
        Ok(reply) => reply,
        Err(_) => {
            return Ok(unknown(
                "国际领奖请求结果未确认，已保留待核对记录，不自动重发",
            ))
        }
    };
    let message = errors::clean(reply.message(), &ctx.current.secrets());
    let already = is_already_checked_in(reply.status, reply.code(), &message);
    let success = reply.ok() && reply.code() == Some(0) && reply.data().is_object() && !already;
    let certain_rejection = (400..500).contains(&reply.status) && reply.status != 408
        || (200..300).contains(&reply.status) && reply.code().is_some_and(|code| code != 0);
    let uncertain = !success && !already && !certain_rejection;
    let amount = if success {
        claimed_credit(reply.data())
    } else {
        None
    };
    let inactive = matches!(reply.code(), Some(1003 | 12302))
        || message.to_ascii_lowercase().contains("activity is offline")
        || message.contains("活动未开启")
        || message.contains("无此活动");
    let mut result = json!({ "success": success, "alreadyCompleted": already, "uncertain": uncertain,
        "outcome": if success { "claimed" } else if already { "done" } else if uncertain { "unknown" } else if inactive { "inactive" } else { "failed" },
        "credit": amount, "code": reply.code(), "status": reply.status,
        "msg": if success { "国际活跃奖励已领取" } else { &message } });
    if success {
        // 金额只投影上游确切字段；不把日活预期30积分填进本次到账。
        let daily = util::number(&reply.data()["daily_credit"])
            .or_else(|| util::number(&reply.data()["dailyCredit"]))
            .filter(|value| *value >= 0.0);
        let bonus = util::number(&reply.data()["bonus_credit"])
            .or_else(|| util::number(&reply.data()["bonusCredit"]))
            .filter(|value| *value >= 0.0);
        result["data"] = json!({
            "credit": amount,
            "points": util::number(&reply.data()["points"]).filter(|value| *value >= 0.0),
            "dailyCredit": daily,
            "bonusCredit": bonus,
            "continuousDays": claimed_days(reply.data()),
        });
    }
    if ctx
        .put(
            "claim",
            &json!({ "day": ctx.day, "pending": uncertain, "settled": success || already,
        "result": result }),
        )
        .is_err()
    {
        util::warning(
            &mut result,
            "国际领奖结果已返回，但台账未保存；下次先核对官方状态",
        );
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_uses_v2_path_with_legacy_fallback() {
        assert_eq!(STATUS, "/v2/billing/meter/checkin-activity-status");
        assert_eq!(LEGACY_STATUS, "/billing/meter/checkin-activity-status");
        assert_eq!(CLAIM, "/v2/billing/meter/daily-checkin");
    }

    #[test]
    fn claimed_credit_supports_direct_and_daily_bonus_fallback() {
        assert_eq!(claimed_credit(&json!({ "credit": 25 })), Some(25.0));
        assert_eq!(claimed_credit(&json!({ "points": 30 })), Some(30.0));
        assert_eq!(
            claimed_credit(&json!({ "daily_credit": 25, "bonus_credit": 50 })),
            Some(75.0)
        );
        assert_eq!(
            claimed_credit(&json!({ "credit": 0, "dailyCredit": 25, "bonusCredit": 0 })),
            Some(25.0)
        );
        assert_eq!(claimed_credit(&json!({ "credit": 0 })), Some(0.0));
        assert_eq!(claimed_credit(&json!({})), None);
    }

    #[test]
    fn claimed_days_reads_continuous_and_cumulative_fields() {
        assert_eq!(claimed_days(&json!({ "continuous_days": 5 })), Some(5));
        assert_eq!(claimed_days(&json!({ "cumulative_days": 3 })), Some(3));
        assert_eq!(claimed_days(&json!({ "streak_days": 7 })), Some(7));
        assert_eq!(claimed_days(&json!({})), None);
    }

    #[test]
    fn already_checked_in_recognizes_code_1001_and_safe_messages() {
        assert!(is_already_checked_in(200, Some(1001), "claimed"));
        assert!(is_already_checked_in(400, Some(1001), ""));
        assert!(is_already_checked_in(
            400,
            Some(10001),
            "今天已签到，请明天再来"
        ));
        assert!(is_already_checked_in(
            200,
            Some(14001),
            "Already checked in today"
        ));
        assert!(!is_already_checked_in(400, Some(10001), "已签到失败"));
        assert!(!is_already_checked_in(
            400,
            Some(10001),
            "未签到，已签到人数为 0"
        ));
        assert!(!is_already_checked_in(500, Some(1001), "server error"));
    }
}
