//! TRAE 国际版美元用量查询（`/trae/api/v1/pay/user_current_entitlement_list`）。
//! 按账号区域选择 `api-sg-central.trae.ai` 或 `api-us-east.trae.ai`。

use super::{
    client, credentials, endpoints, headers, refresh,
    usage_packs::{self as packs, Balance},
    util,
};
use agent2api_wasm_sdk::{json, Error, Result, Value};

fn round2(value: f64) -> f64 {
    (value * 100.0).round() / 100.0
}

fn wallet(kind: &str, name: &str, unit: &str, balance: &Balance) -> Value {
    let mut value = json!({
        "type": kind,
        "displayName": name,
        "unit": unit,
        "unlimited": balance.unlimited,
        "balanceView": if balance.unlimited {
            "不限".to_string()
        } else if let Some(n) = balance.remain {
            format!("剩 ${:.2}", round2(n))
        } else {
            "未知".into()
        }
    });
    if !balance.unlimited {
        for (key, value_num) in [
            ("balance", balance.remain.map(round2)),
            ("total", balance.total.map(round2)),
            ("used", balance.used.map(round2)),
        ] {
            if let Some(number) = value_num {
                value[key] = json!(number);
            }
        }
    }
    value
}

pub fn sources(report: &Value) -> Value {
    let sources: Vec<Value> = report["wallets"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|wallet| {
            let id = wallet["type"].as_str()?;
            if !matches!(id, "dollar_usage" | "fast_request" | "plan_quota") {
                return None;
            }
            let mut out = json!({
                "id": id,
                "provider": crate::PROVIDER_ID,
                "label": wallet["displayName"],
                "unit": wallet["unit"],
                "unlimited": wallet["unlimited"] == true
            });
            for (target, field) in [("remaining", "balance"), ("total", "total"), ("used", "used")]
            {
                if let Some(value) = util::number(&wallet[field]) {
                    out[target] = json!(value);
                }
            }
            Some(out)
        })
        .collect();
    json!(sources)
}

fn read(secret: &Value) -> Result<Value> {
    let device = util::text(secret, &["deviceId"]);
    let ent = client::post(
        &format!("{}{}", endpoints::pay_host(secret), endpoints::ENT_USAGE),
        headers::pay(secret, &device)?,
        &json!({}),
    )?
    .accepted()?;

    if ent["user_entitlement_pack_list"]
        .as_array()
        .is_none_or(|rows| {
            rows.len() > 4096
                || rows
                    .iter()
                    .any(|row| !row["entitlement_base_info"].is_object())
        })
    {
        return Err(Error::http(
            502,
            "TRAE 国际版权益包响应缺少有效清单，未把缺失读数记成零",
        ));
    }

    let packs = packs::packs(&ent);
    let selected = packs::select(&packs);
    let basic = selected.map(packs::basic_balance);
    let fast = packs::fast(&packs);
    let official = util::number(&ent["usage_summary"]["total_amount"])
        .zip(util::number(&ent["usage_summary"]["consumed_amount"]));

    let mut wallets = Vec::new();
    let mut available: Option<f64> = None;
    let mut total_opt: Option<f64> = None;
    let mut used_opt: Option<f64> = None;
    let mut unlimited = false;
    let mut unit = "USD";

    if let Some(b) = &basic {
        wallets.push(wallet("dollar_usage", "美元用量（Dollar Usage）", "USD", b));
        unlimited = b.unlimited;
        available = b.remain.map(round2);
        total_opt = b.total.map(round2);
        used_opt = b.used.map(round2);
    } else if let Some((total, consumed)) = official {
        let remain = round2((total - consumed).max(0.0));
        let b = Balance {
            unlimited: false,
            total: Some(round2(total)),
            used: Some(round2(consumed)),
            remain: Some(remain),
        };
        wallets.push(wallet("dollar_usage", "美元用量（Dollar Usage）", "USD", &b));
        available = Some(remain);
        total_opt = Some(round2(total));
        used_opt = Some(round2(consumed));
    }

    if let Some(f) = &fast {
        wallets.push(wallet("fast_request", "快速请求", "次", f));
        if available.is_none() && !unlimited {
            available = f.remain;
            unit = "次";
        }
    }

    let plan = selected
        .and_then(|p| {
            let desc = util::text(&p.base, &["display_desc", "product_name"]);
            if desc.is_empty() { None } else { Some(desc) }
        })
        .unwrap_or_else(|| "Free".to_string());

    let reset_at = selected.and_then(|p| {
        util::millis(&p.data["expire_time"]).or_else(|| util::millis(&p.base["end_time"]))
    });

    let mut report = json!({
        "plan": plan,
        "unit": unit,
        "unlimited": unlimited,
        "wallets": wallets,
        "region": if endpoints::is_us_region(secret) { "US" } else { "SG" },
    });
    if let Some(v) = available {
        report["available"] = json!(v);
        report["balance"] = json!(v);
    }
    if let Some(v) = total_opt {
        report["total"] = json!(v);
    }
    if let Some(v) = used_opt {
        report["used"] = json!(v);
    }
    if let Some(at) = reset_at {
        report["resetAt"] = json!(at);
    }
    Ok(report)
}

pub fn query() -> Result<Value> {
    let record = refresh::ensure(false, None)?;
    let secret = credentials::parse(&record["secret"])?;
    match read(&secret) {
        Ok(report) => Ok(report),
        Err(error) if error.code.as_deref() == Some("trae_session_expired") => {
            let record = refresh::ensure(true, Some(&record["secret"]))?;
            let secret = credentials::parse(&record["secret"])?;
            read(&secret)
        }
        Err(error) => Err(error),
    }
}
