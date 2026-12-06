use agent2api_wasm_sdk::{json, Error, Result, Value};

use crate::{account, endpoints, util};

pub fn overview(current: &account::Snapshot) -> Result<Value> {
    let value = current.web("GET", endpoints::QUOTA, None)?;
    if !value.is_object() {
        return Err(Error::http(502, "百度搭子积分查询没有返回有效对象"));
    }
    Ok(value)
}

fn amounts(value: &Value) -> (Option<f64>, Option<f64>, Option<f64>) {
    let total = util::number(&value["totalPoints"]).filter(|number| *number >= 0.0);
    let used = util::number(&value["usedPoints"]).filter(|number| *number >= 0.0);
    let remaining = total.zip(used).map(|(total, used)| (total - used).max(0.0));
    (total, used, remaining)
}

pub fn packages(value: &Value, protected: &[String]) -> Result<Vec<Value>> {
    let mut rows = Vec::new();
    for (key, label) in [
        ("subscription", "订阅积分"),
        ("incremental", "赠送 / 增量积分"),
    ] {
        let Some(list) = value.get(key).filter(|list| !list.is_null()) else {
            continue;
        };
        let list = list
            .as_array()
            .filter(|list| list.len() <= 2048)
            .ok_or_else(|| Error::http(502, "百度搭子积分包格式异常"))?;
        for (index, package) in list.iter().enumerate() {
            if !package.is_object() {
                return Err(Error::http(502, "百度搭子积分包不是有效对象"));
            }
            if package
                .get("status")
                .and_then(Value::as_str)
                .is_some_and(|status| status != "active")
            {
                continue;
            }
            let (total, used, remaining) = amounts(package);
            let source = util::safe_text(&util::text(package, &["source"]), protected, 100);
            rows.push(json!({ "id": format!("{key}:{index}"), "kind": key, "label": label,
                "packageType": util::safe_text(&util::text(package, &["packageType"]), protected, 100),
                "source": source, "total": total, "used": used, "remaining": remaining,
                "grantedAt": util::timestamp(&package["startDate"]),
                "expiresAt": util::timestamp(&package["expireDate"]), "unit": "积分" }));
        }
    }
    Ok(rows)
}

fn credit_rows(packages: &[Value]) -> Vec<Value> {
    packages
        .iter()
        .map(|package| {
            let label = package["label"].as_str().unwrap_or("积分包");
            let package_type = package["packageType"].as_str().unwrap_or("");
            let source = package["source"].as_str().unwrap_or("");
            let name = if !package_type.is_empty() && !package_type.eq_ignore_ascii_case(label) {
                format!("{label} · {package_type}")
            } else {
                label.to_string()
            };
            let mut row = json!({
                "id": package["id"],
                "name": name,
                "remain": package["remaining"],
                "total": package["total"],
                "used": package["used"],
                "startAt": package["grantedAt"],
                "expireAt": package["expiresAt"],
                "unit": "积分"
            });
            if !source.is_empty() {
                row["grantReason"] = json!(source);
            }
            row
        })
        .collect()
}

pub fn sources(report: &Value) -> Value {
    let wallet = report["wallets"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|wallet| wallet["type"] == "points" || wallet["displayName"] == "搭子积分");
    let legacy_window = report["windows"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|window| window["name"] == "搭子积分" || window["label"] == "搭子积分");
    let remaining = util::number(&report["available"])
        .or_else(|| wallet.and_then(|wallet| util::number(&wallet["remaining"]).or_else(|| util::number(&wallet["balance"]))))
        .or_else(|| legacy_window.and_then(|window| util::number(&window["remaining"]).or_else(|| util::number(&window["balance"]))));
    let total = wallet
        .and_then(|wallet| util::number(&wallet["limit"]).or_else(|| util::number(&wallet["total"])))
        .or_else(|| legacy_window.and_then(|window| util::number(&window["total"])));
    let used = wallet
        .and_then(|wallet| util::number(&wallet["used"]))
        .or_else(|| legacy_window.and_then(|window| util::number(&window["used"])));
    match remaining {
        Some(remaining) => json!([{
            "id": "points",
            "provider": endpoints::PROVIDER,
            "label": "搭子积分",
            "remaining": remaining,
            "total": total,
            "used": used,
            "unit": "积分",
            "unlimited": false
        }]),
        None => json!([]),
    }
}

fn build_report(data: &Value, protected: &[String], now: i64) -> Result<Value> {
    let rows = packages(data, protected)?;
    let packages = rows
        .into_iter()
        .filter(|package| {
            package["expiresAt"]
                .as_i64()
                .is_none_or(|expires| expires > now)
        })
        .collect::<Vec<_>>();
    let (total, used, remaining) = amounts(data);
    let mut wallets = Vec::new();
    if remaining.is_some() || total.is_some() || used.is_some() {
        wallets.push(json!({
            "type": "points",
            "displayName": "搭子积分",
            "balance": remaining,
            "remaining": remaining,
            "limit": total,
            "used": used,
            "unit": "积分"
        }));
    }
    let credits = credit_rows(&packages);
    let mut report = json!({
        "provider": endpoints::PROVIDER,
        "plan": match data["isSubscribed"].as_bool() {
            Some(true) => "搭子订阅账号",
            Some(false) => "搭子体验账号",
            None => "百度搭子"
        },
        "available": remaining,
        "unit": "积分",
        "wallets": wallets,
        "credits": credits,
        "packages": packages,
        "throttled": data["modelThrottleInfo"]["throttled"].as_bool(),
        "message": "积分包和到期时间来自官方接口；缺少读数时留空，不估算余额。"
    });
    if remaining.is_none() {
        report["error"] = json!("百度搭子接口未返回完整的总积分与已用积分，剩余积分未知");
    }
    report["quotaSources"] = sources(&report);
    Ok(report)
}

pub fn query() -> Result<Value> {
    let current = account::current()?;
    let data = overview(&current)?;
    let protected = current.protected();
    let now = util::now()?;
    build_report(&data, &protected, now)
}

pub fn records(payload: &Value, charge: bool) -> Result<Value> {
    let current = account::current()?;
    let now = util::now()?;
    let start = util::timestamp(&payload["startAt"]).unwrap_or(now - 30 * 86_400_000);
    let end = util::timestamp(&payload["endAt"]).unwrap_or(now);
    if start >= end || end - start > 366 * 86_400_000 {
        return Err(Error::http(400, "积分明细时间范围必须在一年以内"));
    }
    let page = payload["page"].as_u64().unwrap_or(1).clamp(1, 1000);
    let limit = payload["limit"].as_u64().unwrap_or(20).clamp(1, 100);
    let path = format!(
        "/api/dumate/points/records/{}?startAt={}&endAt={}&page={page}&limit={limit}",
        if charge { "charge" } else { "usage" },
        start / 1000,
        end / 1000
    );
    current.web("GET", &path, None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_report_exposes_available_credits_and_points_source() -> Result<()> {
        let now = 1_795_000_000_000_i64;
        let payload = json!({
            "isSubscribed": true,
            "totalPoints": 5310.0,
            "usedPoints": 0.0,
            "subscription": [{
                "status": "active",
                "packageType": "月度订阅",
                "source": "会员发放",
                "totalPoints": 3000.0,
                "usedPoints": 0.0,
                "startDate": 1_794_000_000_000_i64,
                "expireDate": 1_795_968_000_000_i64
            }],
            "incremental": [{
                "status": "active",
                "packageType": "每日签到",
                "source": "登录奖励",
                "totalPoints": 2310.0,
                "usedPoints": 0.0,
                "startDate": 1_794_500_000_000_i64,
                "expireDate": 1_795_500_000_000_i64
            }]
        });
        let report = build_report(&payload, &[], now)?;
        assert_eq!(report["available"], json!(5310.0));
        assert_eq!(report["unit"], json!("积分"));
        assert!(report.get("windows").is_none());
        assert_eq!(report["quotaSources"][0]["id"], json!("points"));
        assert_eq!(report["quotaSources"][0]["remaining"], json!(5310.0));
        assert_eq!(report["credits"][0]["remain"], json!(3000.0));
        assert_eq!(report["credits"][0]["expireAt"], json!(1_795_968_000_000_i64));
        assert_eq!(report["packages"][0]["remaining"], json!(3000.0));
        // 兼容旧缓存形状传给 quota.sources
        let legacy = json!({
            "windows": [{ "name": "搭子积分", "remaining": 5310.0, "total": 5310.0, "used": 0.0 }]
        });
        assert_eq!(sources(&legacy)[0]["remaining"], json!(5310.0));
        Ok(())
    }
}
