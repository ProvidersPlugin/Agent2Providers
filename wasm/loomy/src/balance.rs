//! 优先读 Loomy 2.0 Workspace 积分汇总（只读，不触发写接口），不可用时回退旧版 V2 流水摘要。
//! 未签到（status=available 且 daily=0）时如实报 0，绝不展示旧接口的名义每日余额或倒推已用上限。

use agent2api_wasm_sdk::{self as sdk, json, Result, Value};

use super::{
    account,
    client::{self, WorkspaceError},
    errors, ID,
};

pub const SUMMARY_PATH: &str = "/api/workspace/auth/points-summary";
const LEGACY_RECORDS_PATH: &str =
    "/api/v2/points/records?pageNo=1&pageSize=1&direction=debit&granularity=chat";

pub fn number(value: &Value, key: &str) -> Option<f64> {
    value[key]
        .as_f64()
        .or_else(|| value[key].as_str()?.trim().parse().ok())
        .filter(|number| number.is_finite())
}

fn first_number(value: &Value, keys: &[&str]) -> Option<f64> {
    keys.iter().find_map(|key| number(value, key))
}

pub fn data(payload: &Value) -> &Value {
    payload
        .pointer("/data/data")
        .filter(|value| value.is_object())
        .unwrap_or(&payload["data"])
}

pub fn has_workspace_fields(summary: &Value) -> bool {
    first_number(
        summary,
        &[
            "permanent",
            "balance",
            "permanentPoints",
            "currentBalance",
            "longTermPoints",
            "daily",
            "dailyBalance",
            "dailyPoints",
            "dailyGiftPoints",
        ],
    )
    .is_some()
        || summary.get("dailyCheckIn").is_some_and(Value::is_object)
}

pub fn read_workspace_summary(record: &Value) -> std::result::Result<Value, WorkspaceError> {
    let session = account::token(&record["secret"]).map_err(WorkspaceError::Auth)?;
    let summary = client::workspace_request("GET", SUMMARY_PATH, &session, None, "积分汇总查询")?;
    account::ensure_current(record).map_err(WorkspaceError::Precondition)?;
    Ok(summary)
}

fn read_legacy_records(record: &Value) -> Result<Value> {
    let session = account::token(&record["secret"])?;
    let payload = client::token_request("GET", LEGACY_RECORDS_PATH, &session, None, "积分查询")?;
    errors::ensure_success(&payload, "积分查询", &session)?;
    account::ensure_current(record)?;
    Ok(payload)
}

fn beijing_next_midnight(now_ms: i64) -> i64 {
    (now_ms + 8 * 3_600_000).div_euclid(86_400_000) * 86_400_000 + 86_400_000 - 8 * 3_600_000
}

fn parse_rfc3339_ms(raw: &str) -> Option<i64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    chrono::DateTime::parse_from_rfc3339(trimmed)
        .ok()
        .map(|dt| dt.timestamp_millis())
}

fn build_report(
    permanent: Option<f64>,
    daily: Option<f64>,
    available: Option<f64>,
    daily_limit: Option<f64>,
    daily_used: Option<f64>,
    reset_at: i64,
) -> Value {
    let available = available
        .or_else(|| match (permanent, daily) {
            (Some(p), Some(d)) => Some(p + d),
            (Some(p), None) => Some(p),
            (None, Some(d)) => Some(d),
            (None, None) => None,
        })
        .filter(|number| number.is_finite());
    let wallets = vec![
        json!({ "type": "permanent_points", "displayName": "永久积分", "balance": permanent }),
        json!({ "type": "daily_points", "displayName": "每日赠送积分", "balance": daily,
            "remaining": daily, "limit": daily_limit, "used": daily_used, "resetAt": reset_at }),
    ];
    let mut sources = Vec::new();
    if let Some(available) = available {
        sources.push(json!({ "id": "account", "label": "账号主额度", "provider": ID,
            "unit": "积分", "remaining": available, "total": null, "used": null, "unlimited": false }));
    }
    if let Some(permanent) = permanent {
        sources.push(
            json!({ "id": "wallet:permanent_points", "label": "永久积分", "provider": ID,
            "unit": "积分", "remaining": permanent, "total": null, "used": null }),
        );
    }
    if let Some(daily) = daily {
        sources.push(json!({ "id": "wallet:daily_points", "label": "每日赠送积分", "provider": ID,
            "unit": "积分", "remaining": daily, "total": daily_limit, "used": daily_used, "resetAt": reset_at }));
    }
    json!({
        "available": available,
        "unit": "积分",
        "wallets": wallets,
        "credits": [
            { "name": "永久积分", "remain": permanent },
            { "name": "每日赠送积分", "remain": daily, "daily": true }
        ],
        "quotaSources": sources
    })
}

pub fn from_workspace_summary(summary: &Value, now_ms: i64) -> Value {
    let permanent = first_number(
        summary,
        &[
            "permanent",
            "balance",
            "permanentPoints",
            "currentBalance",
            "longTermPoints",
        ],
    );
    let daily = first_number(
        summary,
        &["daily", "dailyBalance", "dailyPoints", "dailyGiftPoints"],
    );
    let checkin = summary.get("dailyCheckIn").filter(|value| value.is_object());
    let status = checkin
        .and_then(|item| item["status"].as_str())
        .map(str::trim);
    let checkin_amount = checkin
        .and_then(|item| number(item, "amount"))
        .filter(|amount| *amount >= 0.0);
    // Loomy 2.0 每日手动签到未领前（available 且 daily=0）不倒推「已用 5000」。
    let waiting_checkin = status == Some("available") && daily == Some(0.0);
    let explicit_limit =
        first_number(summary, &["dailyLimitPoints", "dailyLimit", "daily_limit"])
            .filter(|limit| *limit >= 0.0);
    let daily_limit = if waiting_checkin {
        None
    } else if let Some(limit) = explicit_limit {
        Some(daily.map_or(limit, |d| limit.max(d)))
    } else if status == Some("claimed") || daily.is_some_and(|d| d > 0.0) {
        checkin_amount.map(|amount| daily.map_or(amount, |d| amount.max(d)))
    } else {
        None
    };
    let daily_used = if waiting_checkin {
        None
    } else {
        number(summary, "dailyConsumedPoints")
            .filter(|used| *used >= 0.0)
            .or_else(|| daily_limit.zip(daily).map(|(limit, d)| (limit - d).max(0.0)))
    };
    let reset_at = checkin
        .and_then(|item| item["resetsAt"].as_str())
        .and_then(parse_rfc3339_ms)
        .unwrap_or_else(|| beijing_next_midnight(now_ms));
    let available = number(summary, "availableBalance");
    build_report(permanent, daily, available, daily_limit, daily_used, reset_at)
}

pub fn from_legacy_records(payload: &Value, now_ms: i64) -> Value {
    let data = data(payload);
    let permanent = number(data, "balance");
    // 旧流水接口里 dailyBalance 是实际每日余额；仅在缺失时才回落 dailyRemainingPoints。
    let daily = number(data, "dailyBalance").or_else(|| number(data, "dailyRemainingPoints"));
    let available = number(data, "availableBalance");
    let daily_limit = number(data, "dailyLimitPoints").filter(|number| *number >= 0.0);
    let daily_used = number(data, "dailyConsumedPoints")
        .filter(|number| *number >= 0.0)
        .or_else(|| daily_limit.zip(daily).map(|(limit, d)| (limit - d).max(0.0)));
    let reset_at = beijing_next_midnight(now_ms);
    build_report(permanent, daily, available, daily_limit, daily_used, reset_at)
}

pub fn query() -> Result<Value> {
    let record = account::current()?;
    let now_ms = sdk::now();
    match read_workspace_summary(&record) {
        Ok(summary) if has_workspace_fields(&summary) => {
            return Ok(from_workspace_summary(&summary, now_ms));
        }
        Err(WorkspaceError::Auth(error))
        | Err(WorkspaceError::Disabled(error))
        | Err(WorkspaceError::Precondition(error)) => {
            return Err(error);
        }
        Ok(_) | Err(WorkspaceError::NotFound(_)) | Err(WorkspaceError::Network(_)) | Err(WorkspaceError::Business { .. }) => {
            // 仅在 Workspace 汇总不可用或空档案时只读回退旧版流水摘要，不在查询时写 first-login。
        }
    }
    let payload = read_legacy_records(&record)?;
    Ok(from_legacy_records(&payload, now_ms))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workspace_summary_reports_zero_daily_without_fake_usage_before_checkin() {
        let summary = json!({
            "permanent": 1443,
            "daily": 0,
            "dailyCheckIn": {
                "status": "available",
                "amount": 5000,
                "businessDate": "2026-12-27",
                "resetsAt": "2026-12-27T16:00:00.000Z"
            }
        });
        let report = from_workspace_summary(&summary, 1_798_358_400_000);
        assert_eq!(report["available"], 1443.0);
        assert_eq!(report["wallets"][0]["balance"], 1443.0);
        assert_eq!(report["wallets"][1]["balance"], 0.0);
        assert!(report["wallets"][1]["limit"].is_null());
        assert!(report["wallets"][1]["used"].is_null());
        assert_eq!(report["credits"][1]["remain"], 0.0);
        assert_eq!(report["credits"][1]["daily"], true);
    }

    #[test]
    fn workspace_summary_computes_daily_limit_used_and_reset_after_checkin() {
        let summary = json!({
            "permanent": 1443,
            "daily": 3200,
            "dailyCheckIn": {
                "status": "claimed",
                "amount": 5000,
                "businessDate": "2026-12-27",
                "resetsAt": "2026-12-27T16:00:00.000Z"
            }
        });
        let expected_reset = chrono::DateTime::parse_from_rfc3339("2026-12-27T16:00:00.000Z")
            .unwrap()
            .timestamp_millis();
        let report = from_workspace_summary(&summary, 1_798_358_400_000);
        assert_eq!(report["available"], 4643.0);
        assert_eq!(report["wallets"][1]["balance"], 3200.0);
        assert_eq!(report["wallets"][1]["limit"], 5000.0);
        assert_eq!(report["wallets"][1]["used"], 1800.0);
        assert_eq!(report["wallets"][1]["resetAt"], expected_reset);
        assert_eq!(report["quotaSources"][2]["remaining"], 3200.0);
        assert_eq!(report["quotaSources"][2]["total"], 5000.0);
        assert_eq!(report["quotaSources"][2]["used"], 1800.0);
    }

    #[test]
    fn legacy_records_prefers_daily_balance_over_nominal_remaining_points() {
        let legacy = json!({
            "code": "000000",
            "data": {
                "balance": 5000,
                "dailyBalance": 0,
                "dailyRemainingPoints": 5000,
                "dailyLimitPoints": 5000
            }
        });
        let report = from_legacy_records(&legacy, 1_798_358_400_000);
        assert_eq!(report["available"], 5000.0);
        assert_eq!(report["wallets"][1]["balance"], 0.0);
        assert_eq!(report["credits"][1]["remain"], 0.0);
    }
}
