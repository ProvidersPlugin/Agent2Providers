//! 各来源只读元数据，营销资源不加载、不执行；匿名目录不扩大自动领取范围。
use std::collections::BTreeMap;
use agent2api_wasm_sdk::{json, Error, Result, Value};
use super::{account, config, network::{self, integer, text, ZCODE}, claim_types::{self, Plan, Discovery, Owned, Entitlement}, usage_billing};

pub fn billing(record: &Value, anonymous: bool, version: &str) -> Result<Option<Vec<Plan>>> {
    let jwt = if anonymous { String::new() } else { account::jwt(&record["secret"]) };
    let mid = if anonymous { network::uuid()? } else { account::mid(&record["secret"]) };
    let reply = network::request("GET", &config::billing_url("preview", version), config::billing_headers(&jwt, &mid), None)?;
    if reply.status == 404 { return Ok(None); }
    let data = network::envelope(reply, "ZCode 套餐预览")?;
    if !data.is_null() && !data.is_object() || data.get("plans").is_some_and(|plans| !plans.is_null() && !plans.is_array()) {
        return Err(Error::http(502, "ZCode 套餐预览格式无效"));
    }
    Ok(Some(data["plans"].as_array().into_iter().flatten().filter_map(Plan::parse).collect()))
}

fn marketing_headers(record: &Value, version: &str) -> Value {
    let mut headers = config::billing_headers(&account::jwt(&record["secret"]), &account::mid(&record["secret"]));
    headers["X-Client-Language"] = json!("zh-CN");
    headers["X-ZCode-App-Version"] = json!(version);
    headers["X-Platform"] = json!(config::PLATFORM);
    headers
}

fn parse_marketing_data(data: &Value) -> Result<Vec<Plan>> {
    if data.is_null() {
        return Ok(Vec::new());
    }
    if !data.is_object() {
        return Err(Error::http(502, "ZCode 营销活动响应格式无效"));
    }
    if data["deliveries"].is_null() {
        return Ok(Vec::new());
    }
    let deliveries = data["deliveries"]
        .as_array()
        .filter(|items| items.len() <= 32)
        .ok_or_else(|| Error::http(502, "ZCode 营销活动列表格式无效"))?;
    let mut plans = Vec::new();
    for delivery in deliveries {
        let campaign = claim_types::identifier(&delivery["campaign_id"]);
        let mut metadata = BTreeMap::new();
        let mut actions = Vec::new();
        let mut budget = 4096;
        collect(delivery, 0, &mut budget, &mut metadata, &mut actions);
        let mut found = Vec::new();
        for id in actions {
            let mut plan = metadata.get(&id).cloned().unwrap_or_else(|| Plan::named(&id));
            if plan.priority == 0 {
                plan.priority = integer(&delivery["priority"]).unwrap_or(0);
            }
            if let Some(campaign) = campaign {
                plan.marketing_campaign_ids.push(campaign.to_string());
            }
            found.push(plan);
        }
        claim_types::merge(&mut plans, found);
    }
    Ok(plans)
}

pub fn marketing(record: &Value, version: &str) -> Result<Vec<Plan>> {
    let reply = network::request("GET", &format!("{ZCODE}/api/v1/marketing/touch?seq=0"), marketing_headers(record, version), None)?;
    if reply.status == 404 { return Ok(Vec::new()); }
    let data = network::envelope(reply, "ZCode 营销套餐查询")?;
    parse_marketing_data(&data)
}

fn collect(
    value: &Value,
    depth: usize,
    remaining: &mut usize,
    metadata: &mut BTreeMap<String, Plan>,
    actions: &mut Vec<String>,
) {
    if depth > 12 || *remaining == 0 { return; }
    *remaining -= 1;
    match value {
        Value::Array(items) => {
            for item in items {
                collect(item, depth + 1, remaining, metadata, actions);
                if *remaining == 0 { break; }
            }
        }
        Value::Object(fields) => {
            if value["type"] == "claim_zcode_plan" {
                if let Some(id) = claim_types::identifier(&value["args"]["plan_id"]) {
                    if !actions.iter().any(|known| known == id) {
                        actions.push(id.to_string());
                    }
                }
            }
            if let Some(plan) = Plan::parse(value) {
                match metadata.get_mut(&plan.plan_id) {
                    Some(previous) => previous.merge(plan),
                    None => { metadata.insert(plan.plan_id.clone(), plan); }
                }
            }
            for value in fields.values() {
                collect(value, depth + 1, remaining, metadata, actions);
                if *remaining == 0 { break; }
            }
        }
        _ => {}
    }
}

pub fn confirm(record: &Value, version: &str, campaign: &str) -> Result<()> {
    let reply = network::request("POST", &format!("{ZCODE}/api/v1/marketing/touch/action"), marketing_headers(record, version),
        Some(&json!({ "campaign_id": campaign, "action_type": "confirm" })))?;
    network::envelope(reply, "ZCode 营销领取回执").map(|_| ())
}

pub fn ownership(record: &Value) -> Result<Vec<Owned>> {
    let value = usage_billing::fetch(record)?;
    Ok(value["plans"].as_array().into_iter().flatten().filter_map(|plan| {
        let id = claim_types::identifier(&plan["planId"])?;
        Some(Owned { plan_id: id.into(), user_plan_id: plan["userPlanId"].as_str().map(str::to_string),
            name: text(plan, &["name"]), state: text(plan, &["state"]), starts_at: integer(&plan["startsAt"]),
            ends_at: integer(&plan["endsAt"]), pending_until: integer(&plan["pendingUntil"]),
            entitlements: plan["entitlements"].as_array().into_iter().flatten().filter_map(|item| {
                Some(Entitlement { show_name: item["showName"].as_str()?.into(), unit_type: text(item, &["unitType"]),
                    grant_units: integer(&item["grantUnits"]), period: text(item, &["period"]), effective_at: integer(&item["effectiveAt"]) })
            }).collect() })
    }).collect())
}

pub fn account_sources(record: &Value, version: &str, snapshot: &mut Discovery) -> Result<()> {
    match billing(record, false, version) {
        Ok(plans) => {
            snapshot.failures.remove("previewError"); snapshot.deployed |= plans.is_some();
            if let Some(plans) = plans {
                snapshot.account_ids.extend(plans.iter().map(|plan| plan.plan_id.clone()));
                claim_types::merge(&mut snapshot.plans, plans);
            }
        }
        Err(error) if error.code.as_deref() == Some("forbidden") => return Err(error),
        Err(error) => { snapshot.failures.insert("previewError".into(), error.message); }
    }
    match marketing(record, version) {
        Ok(plans) => {
            snapshot.failures.remove("marketingError"); snapshot.deployed |= !plans.is_empty();
            snapshot.marketing_ids.extend(plans.iter().map(|plan| plan.plan_id.clone()));
            claim_types::merge(&mut snapshot.plans, plans);
        }
        Err(error) if error.code.as_deref() == Some("forbidden") => return Err(error),
        Err(error) => { snapshot.failures.insert("marketingError".into(), error.message); }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn marketing_headers_include_platform_and_version() {
        let record = json!({"secret": {"jwt": "jwt-tok", "deviceMid": "mid-1"}});
        let headers = marketing_headers(&record, "4.0.0");
        assert_eq!(headers["X-Platform"], json!(config::PLATFORM));
        assert_eq!(headers["X-ZCode-App-Version"], json!("4.0.0"));
        assert_eq!(headers["X-Client-Language"], json!("zh-CN"));
    }

    #[test]
    fn parses_null_data_null_deliveries_and_nested_claim_actions() {
        assert!(parse_marketing_data(&Value::Null).is_ok_and(|plans| plans.is_empty()));
        assert!(
            parse_marketing_data(&json!({"deliveries": null})).is_ok_and(|plans| plans.is_empty())
        );
        assert!(parse_marketing_data(&json!("invalid")).is_err());
        assert!(parse_marketing_data(&json!({"deliveries": "bad"})).is_err());

        let nested = json!({
            "deliveries": [{
                "campaign_id": "camp-1",
                "priority": 5,
                "custom_slot": {
                    "items": [{
                        "action": {
                            "type": "claim_zcode_plan",
                            "args": { "plan_id": "plan-nested-1" }
                        }
                    }],
                    "meta": {
                        "zcode_plan": {
                            "plan_id": "plan-nested-1",
                            "name": "ZCODE GLOBAL BUILD",
                            "starts_at": 1793703600,
                            "ends_at": 1793754000
                        }
                    }
                }
            }]
        });
        let plans = parse_marketing_data(&nested).expect("nested marketing plan should parse");
        assert_eq!(plans.len(), 1);
        assert_eq!(plans[0].plan_id, "plan-nested-1");
        assert_eq!(plans[0].name, "ZCODE GLOBAL BUILD");
        assert_eq!(plans[0].priority, 5);
        assert_eq!(plans[0].starts_at, Some(1793703600));
        assert_eq!(plans[0].ends_at, Some(1793754000));
        assert_eq!(plans[0].marketing_campaign_ids, vec!["camp-1"]);
    }
}
