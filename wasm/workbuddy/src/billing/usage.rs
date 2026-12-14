//! 积分汇总、资源包与企业额度保持既有前端契约；未知数值不伪装成零。

use chrono::{FixedOffset, NaiveDateTime, TimeZone};
use serde_json::{json, Map, Value};

use crate::{account, session::Session, util};
use agent2api_wasm_sdk::Result;
fn json_number(value: f64) -> Value {
    json!(value)
}
fn js_int_string(value: f64) -> String {
    value.to_string()
}
fn to_int(value: &Value) -> Option<i64> {
    util::integer(value)
}
fn time_or_null(value: Option<&Value>) -> Option<i64> {
    value.and_then(util::time)
}

use super::commodity::{
    self, codes, is_bonus, is_daily_credit, is_plan_base, label_of, plan_priority,
};
use super::resources;

pub fn query_usage(current: &Session) -> Result<Value> {
    if account::personal(&current.secret) {
        get_personal_usage(current)
    } else {
        get_enterprise_usage(current)
    }
}

fn get_personal_usage(current: &Session) -> Result<Value> {
    let fetched = resources::fetch(current)?;
    Ok(personal_usage_from(&fetched.accounts, fetched.summary))
}

fn personal_usage_from(accounts: &[Value], summary: Option<(f64, f64)>) -> Value {
    let mut packs: Vec<Value> = accounts.iter().map(resource_of).collect();
    packs.sort_by(|a, b| {
        plan_priority(a.get("packageCode").and_then(Value::as_str))
            .cmp(&plan_priority(b.get("packageCode").and_then(Value::as_str)))
            .then_with(|| {
                a.get("expireAt")
                    .and_then(Value::as_i64)
                    .unwrap_or(i64::MAX)
                    .cmp(
                        &b.get("expireAt")
                            .and_then(Value::as_i64)
                            .unwrap_or(i64::MAX),
                    )
            })
    });
    let aggregate = |field: &str| {
        packs.iter().try_fold(0.0, |sum, item| {
            resources::number(item.get(field)).map(|value| sum + value)
        })
    };
    let total = summary
        .map(|(total, _)| total)
        .or_else(|| aggregate("total"));
    let left = summary
        .map(|(_, left)| left)
        .or_else(|| aggregate("left"));
    let used = total.zip(left).map(|(total, left)| (total - left).max(0.0));
    let find = |wanted: &[&str]| {
        packs.iter().find(|item| {
            item.get("packageCode")
                .and_then(Value::as_str)
                .is_some_and(|code| wanted.contains(&code))
        })
    };
    let flagship = find(&[codes::FLAGSHIP]);
    let advanced = find(&[codes::ADVANCED]);
    let pro = find(&[codes::PRO_YEAR, codes::PRO_MON, codes::PRO_MON_PLUS]);
    let youth = find(&[codes::YOUTH]);
    let trial = find(&[codes::PRO_TRIAL_MON, codes::PRO_TRIAL_YEAR]);
    let active = flagship
        .or(advanced)
        .or(pro)
        .or(youth)
        .or(trial)
        .or_else(|| packs.first());
    let edition = if flagship.is_some() {
        "flagship"
    } else if advanced.is_some() {
        "advanced"
    } else if youth.is_some() && pro.is_none() {
        "youth"
    } else if pro.is_some() {
        "pro"
    } else if trial.is_some() {
        "pro_trial"
    } else {
        "free"
    };
    let is_paid_plan = matches!(edition, "flagship" | "advanced" | "youth" | "pro");
    let subscription_expire = active.and_then(|item| {
        if is_paid_plan {
            item.get("planExpireAt").or_else(|| item.get("expireAt"))
        } else {
            item.get("expireAt")
        }
    });
    json!({
        "kind": "personal", "editionType": edition, "isPro": pro.is_some(),
        "isTrial": trial.is_some() && pro.is_none() && advanced.is_none() && flagship.is_none() && youth.is_none(),
        "planName": active.and_then(|item| item.get("name")).and_then(Value::as_str).unwrap_or(""),
        "packageCode": active.and_then(|item| item.get("packageCode")),
        "usageTotal": total.map(js_int_string), "usageLeft": left.map(js_int_string), "usageUsed": used.map(js_int_string),
        "expireAt": subscription_expire,
        "refreshAt": active.and_then(|item| item.get("refreshAt")),
        "autoRenew": active.and_then(|item| item.get("autoRenew")).and_then(Value::as_bool).unwrap_or(false),
        "resources": packs,
    })
}

fn resource_of(item: &Value) -> Value {
    let code = item
        .get("PackageCode")
        .and_then(Value::as_str)
        .unwrap_or("");
    let daily = is_daily_credit(code);
    let (total, left) = resources::capacity(item);
    let name = item
        .get("PackageName")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .or_else(|| label_of(code))
        .unwrap_or(code);
    let mut pack = Map::new();
    pack.insert("name".into(), json!(name));
    pack.insert("packageCode".into(), json!(code));
    pack.insert("isDaily".into(), json!(daily));
    if let Some(id) = item.get("ResourceId").filter(|id| !id.is_null()) {
        pack.insert("id".into(), id.clone());
    }
    for (key, value) in [
        ("total", total),
        ("left", left),
        (
            "used",
            total.zip(left).map(|(total, left)| (total - left).max(0.0)),
        ),
    ] {
        if let Some(value) = value {
            pack.insert(key.into(), json_number(value));
        }
    }
    let start = billing_time(item.get("DeductionStartTime"))
        .or_else(|| billing_time(item.get("CycleStartTime")));
    let declared_expire = billing_time(item.get("DeductionEndTime"))
        .or_else(|| billing_time(item.get("ExpiredTime")))
        .or_else(|| billing_time(item.get("PackageEndTime")));
    let cycle_end = billing_time(item.get("CycleEndTime"));
    // `DeductionEndTime` 对体验版/试用类包是「发放 + 99 个月」的账期上限哨兵，
    // 对包年/多周期付费套餐则是整个订阅截止时间；而当期积分都在 `CycleEndTime`
    // 到期清零，因此单份积分包有效期取较小值，另保留 `planExpireAt` 供付费套餐汇总使用。
    let expire = if daily {
        cycle_end
    } else {
        match (declared_expire, cycle_end) {
            (Some(declared), Some(cycle)) => Some(declared.min(cycle)),
            (declared, cycle) => declared.or(cycle),
        }
    };
    let plan_expire = if daily {
        cycle_end
    } else {
        declared_expire.or(cycle_end)
    };
    let refresh = if daily {
        None
    } else {
        cycle_end.map(|time| time.saturating_add(1000))
    };
    for (key, value) in [
        ("startAt", start),
        ("createAt", billing_time(item.get("CreateTime"))),
        ("expireAt", expire),
        ("planExpireAt", plan_expire),
        ("refreshAt", refresh),
    ] {
        if let Some(value) = value {
            pack.insert(key.into(), json!(value));
        }
    }
    pack.insert(
        "autoRenew".into(),
        json!(resources::number(item.get("AutoRenewFlag")) == Some(1.0)),
    );
    if let Some(reason) = item
        .get("AccountAttributes")
        .and_then(Value::as_array)
        .and_then(|attributes| {
            attributes.iter().find(|attribute| {
                attribute.get("Key").and_then(Value::as_str) == Some("grantReason")
            })
        })
        .and_then(|attribute| attribute.get("Value"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|reason| !reason.is_empty())
    {
        pack.insert("grantReason".into(), json!(reason));
    }
    Value::Object(pack)
}

fn billing_time(value: Option<&Value>) -> Option<i64> {
    if let Some(text) = value.and_then(Value::as_str) {
        if let Ok(naive) = NaiveDateTime::parse_from_str(text.trim(), "%Y-%m-%d %H:%M:%S") {
            return FixedOffset::east_opt(8 * 3600)?
                .from_local_datetime(&naive)
                .single()
                .map(|time| time.timestamp_millis());
        }
    }
    time_or_null(value).filter(|time| *time > 0)
}

fn get_enterprise_usage(current: &Session) -> Result<Value> {
    let data = super::request(
        current,
        "POST",
        "/v2/billing/meter/get-enterprise-user-usage",
        None,
    )?;
    let usage = data.get("data").unwrap_or(&data);
    let limit = usage
        .get("limitNum")
        .or_else(|| usage.get("limit_num"))
        .and_then(|value| {
            value
                .as_f64()
                .or_else(|| value.as_str().and_then(|text| text.trim().parse().ok()))
        })
        .filter(|value| value.is_finite());
    let credit = resources::number(usage.get("credit").or_else(|| usage.get("used_num")));
    let unlimited = limit == Some(-1.0);
    let total = limit.filter(|value| *value >= 0.0);
    let left = total
        .zip(credit)
        .map(|(limit, credit)| (limit - credit).max(0.0));
    let account_type = current
        .secret
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("");
    let edition = match account_type {
        "ultimate" => "ultimate",
        "exclusive" => "exclusive",
        _ => "enterprise",
    };
    Ok(json!({
        "kind": "enterprise", "editionType": edition, "unlimited": unlimited,
        "usageLeft": if unlimited { Some(commodity::UNLIMITED_USAGE_SENTINEL.to_string()) } else { left.map(js_int_string) },
        "usageTotal": if unlimited { Some(commodity::UNLIMITED_USAGE_SENTINEL.to_string()) } else { total.map(js_int_string) },
        "usageUsed": credit.map(js_int_string), "refreshAt": billing_time(usage.get("cycleResetTime")),
        "resources": [],
    }))
}

pub fn credits_summary_from(usage: &Value) -> Value {
    let kind = usage
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or("personal");
    let unlimited = usage
        .get("unlimited")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if kind == "enterprise" {
        return json!({
            "kind": kind, "unlimited": unlimited,
            "totalLeft": if unlimited { None } else { usage.get("usageLeft").and_then(to_int) },
            "planLeft": Value::Null, "bonusLeft": Value::Null,
        });
    }
    let sum = |filter: fn(Option<&str>) -> bool| -> Option<i64> {
        usage
            .get("resources")
            .and_then(Value::as_array)?
            .iter()
            .filter(|item| filter(item.get("packageCode").and_then(Value::as_str)))
            .try_fold(0.0, |sum, item| {
                resources::number(item.get("left")).map(|left| sum + left)
            })
            .map(|sum| sum.floor() as i64)
    };
    json!({
        "kind": "personal", "unlimited": false,
        "totalLeft": usage.get("usageLeft").and_then(to_int),
        "planLeft": sum(is_plan_base), "bonusLeft": sum(is_bonus),
    })
}

pub fn subscription_of(usage: &Value) -> Option<Value> {
    if usage.get("kind").and_then(Value::as_str) == Some("enterprise") {
        return None;
    }
    let edition = usage.get("editionType").and_then(Value::as_str)?;
    let name = match edition {
        "free" => "Free",
        "pro_trial" => "Trial",
        _ => usage
            .get("planName")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|name| !name.is_empty())?,
    };
    let mut subscription = json!({
        "planName": name,
        "status": match edition { "free" => "免费", "pro_trial" => "试用", _ => "付费" },
    });
    for (from, to) in [
        ("expireAt", "expireAt"),
        ("usageLeft", "remainQuota"),
        ("usageTotal", "totalQuota"),
    ] {
        if let Some(value) = usage.get(from).filter(|value| !value.is_null()) {
            subscription[to] = value.clone();
        }
    }
    Some(subscription)
}

pub fn credit_packs_from(usage: &Value) -> Vec<Value> {
    usage
        .get("resources")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|item| {
            let mut row = Map::new();
            row.insert(
                "name".into(),
                item.get("name").cloned().unwrap_or(json!("")),
            );
            for (from, to) in [
                ("total", "total"),
                ("used", "used"),
                ("left", "remain"),
                ("createAt", "grantAt"),
                ("startAt", "startAt"),
                ("expireAt", "expireAt"),
                ("refreshAt", "refreshAt"),
                ("grantReason", "grantReason"),
            ] {
                if let Some(value) = item.get(from).filter(|value| !value.is_null()) {
                    row.insert(to.into(), value.clone());
                }
            }
            if item.get("isDaily").and_then(Value::as_bool) == Some(true) {
                row.insert("daily".into(), json!(true));
            }
            Value::Object(row)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn free_experience_pack_uses_cycle_end_instead_of_99_month_sentinel() {
        let cycle = billing_time(Some(&json!("2026-12-31 23:59:59"))).unwrap();
        let usage = personal_usage_from(
            &[json!({
                "PackageCode": codes::FREE_MON,
                "PackageName": "Buddy AI个人体验版",
                "CycleCapacitySizePrecise": "500",
                "CycleCapacityRemainPrecise": "420",
                "DeductionEndTime": "2035-02-14 20:43:00",
                "CycleEndTime": "2026-12-31 23:59:59"
            })],
            None,
        );
        let packs = credit_packs_from(&usage);
        assert_eq!(packs.len(), 1);
        assert_eq!(packs[0]["expireAt"], json!(cycle));
        assert!(packs[0].get("planExpireAt").is_none());
        let sub = subscription_of(&usage).unwrap();
        assert_eq!(sub["expireAt"], json!(cycle));
    }

    #[test]
    fn paid_yearly_plan_keeps_subscription_expiry_while_pack_uses_cycle_end() {
        let cycle = billing_time(Some(&json!("2026-12-31 23:59:59"))).unwrap();
        let plan_end = billing_time(Some(&json!("2027-12-01 23:59:59"))).unwrap();
        let usage = personal_usage_from(
            &[json!({
                "PackageCode": codes::PRO_YEAR,
                "PackageName": "专业版包年",
                "CycleCapacitySizePrecise": "2000",
                "CycleCapacityRemainPrecise": "1500",
                "DeductionEndTime": "2027-12-01 23:59:59",
                "CycleEndTime": "2026-12-31 23:59:59"
            })],
            None,
        );
        let packs = credit_packs_from(&usage);
        assert_eq!(packs[0]["expireAt"], json!(cycle));
        let sub = subscription_of(&usage).unwrap();
        assert_eq!(sub["expireAt"], json!(plan_end));
    }
}
