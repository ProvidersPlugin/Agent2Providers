//! 通过官方 `agy usage --json`（及零 token 消耗的 `/credits`）读取账号真实额度窗口、
//! 订阅档位与 AI Credits，并生成与原界面完全一致的分组双列视图和逐模型配额明细。

use super::{account, argon, catalog_shape, errors, model_quotas, models, refresh, settings, usage_windows, util};
use agent2api_wasm_sdk::{antigravity_acp, json, Error, Result, Value};

fn map_usage_error(mut error: Error) -> Error {
    if errors::is_verification_required(&error) {
        error.code = Some("usage_verification_required".into());
    }
    error
}

fn format_credits_wallet(amount: f64) -> Value {
    let text = if amount.fract().abs() < 1e-6 {
        format!("{}", amount.round() as i64)
    } else {
        format!("{amount:.2}")
    };
    json!({
        "type": "ai_credits",
        "displayName": "AI Credits",
        "balance": amount,
        "balanceView": text,
    })
}

fn resolve_tier(tier: &Value, credits: &Value) -> (String, String) {
    let tier_id = util::text(tier, &["id", "tierId", "tier_id"]);
    let tier_name = util::text(
        tier,
        &["name", "displayName", "tierDisplayName", "planName", "plan_name"],
    );
    let credits_plan = util::text(credits, &["planName", "plan_name"]);

    for candidate in [&tier_id, &tier_name, &credits_plan] {
        if candidate.is_empty() {
            continue;
        }
        let norm = usage_windows::normalize_tier(candidate);
        if matches!(
            norm.as_str(),
            "Ultra 5X" | "Ultra 20X" | "Ultra" | "Pro" | "Free"
        ) {
            return (candidate.clone(), norm);
        }
    }
    for candidate in [&tier_name, &credits_plan, &tier_id] {
        if !candidate.is_empty() {
            let norm = usage_windows::normalize_tier(candidate);
            return (candidate.clone(), norm);
        }
    }
    (String::new(), String::new())
}

pub fn query() -> Result<Value> {
    query_inner().map_err(map_usage_error)
}

fn query_inner() -> Result<Value> {
    let record = account::current()?;
    let reply = antigravity_acp::usage(settings::agy_path().as_deref())?;
    let record = refresh::persist_patch(record, &reply["refreshedToken"]);
    let summary = &reply["summary"];
    let tier = &reply["tier"];
    let credits = &reply["credits"];

    let mut catalog = models::for_account(&record).unwrap_or_else(|_| catalog_shape::fallback());
    argon::supplement(&mut catalog, Some(summary));

    let group_readings = model_quotas::collect_groups(Some(summary));
    let per_model = model_quotas::build_from_catalog(&catalog, &group_readings);

    let now_ms = util::now().unwrap_or(0);
    let has_5h = summary["groups"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|g| g["buckets"].as_array().into_iter().flatten())
        .any(|b| usage_windows::window_code(b) == "5h");

    let (raw_tier, normalized_tier) = resolve_tier(tier, credits);
    let paid_tier = if !normalized_tier.is_empty() {
        normalized_tier != "Free"
    } else {
        has_5h
    };

    let (mut wallets, windows, available) =
        usage_windows::wallets_with_models(summary, &catalog, &per_model, paid_tier, now_ms);

    if let Some(amount) = credits
        .get("remainingCredits")
        .or_else(|| credits.get("remaining_credits"))
        .and_then(|v| v.as_f64().or_else(|| v.as_str()?.trim().parse().ok()))
        .filter(|n| n.is_finite() && *n >= 0.0)
    {
        if amount > 0.0 || paid_tier {
            wallets.push(format_credits_wallet(amount));
        }
    }

    let mut result = json!({
        "availableView": available,
        "unit": "%",
        "wallets": wallets,
        "windows": windows,
        "modelQuotas": per_model,
        "raw": { "quotaSummary": summary },
    });
    if !normalized_tier.is_empty() {
        result["raw"]["tier"] = json!(raw_tier);
        result["subscription"] = json!({ "planName": normalized_tier });
    } else if (tier.is_object() || credits.is_object()) && !has_5h {
        result["raw"]["tier"] = json!("");
        result["subscription"] = json!({ "planName": "Free" });
    }
    result["quotaSources"] = usage_windows::sources(&result);
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_agy_cli_snake_case_groups_into_grouped_windows_and_models() {
        let summary = json!({
            "groups": [
                {
                    "name": "Gemini",
                    "buckets": [
                        {
                            "id": "gemini-5h",
                            "name": "5 Hours",
                            "window": "5h",
                            "remaining_fraction": 0.7212,
                            "reset_time": "2026-12-04T13:12:00Z"
                        },
                        {
                            "id": "gemini-weekly",
                            "name": "Weekly",
                            "window": "weekly",
                            "remaining_fraction": 0.9033,
                            "reset_time": "2026-12-11T08:00:00Z"
                        }
                    ]
                },
                {
                    "name": "Claude / GPT Models",
                    "buckets": [
                        {
                            "id": "3p-5h",
                            "name": "5 Hours",
                            "window": "5h",
                            "remaining_fraction": 1.0
                        },
                        {
                            "id": "3p-weekly",
                            "name": "Weekly",
                            "window": "weekly",
                            "remaining_fraction": 0.9605,
                            "reset_time": "2026-12-09T05:00:00Z"
                        }
                    ]
                }
            ]
        });
        let catalog = catalog_shape::fallback();
        let groups = model_quotas::collect_groups(Some(&summary));
        let per_model = model_quotas::build_from_catalog(&catalog, &groups);
        let (_, windows, _) =
            usage_windows::wallets_with_models(&summary, &catalog, &per_model, true, 0);

        assert_eq!(windows.len(), 4);
        assert_eq!(windows[0]["group"], "Gemini");
        assert_eq!(windows[0]["window"], "5h");
        assert_eq!(windows[0]["label"], "Gemini · 5 小时");
        assert_eq!(windows[1]["group"], "Gemini");
        assert_eq!(windows[1]["window"], "weekly");
        assert_eq!(windows[1]["label"], "Gemini · 每周");
        assert_eq!(windows[2]["group"], "Claude/GPT");
        assert_eq!(windows[2]["label"], "Claude/GPT · 5 小时");
        assert_eq!(windows[3]["group"], "Claude/GPT");
        assert_eq!(windows[3]["label"], "Claude/GPT · 每周");
        assert!(!per_model.is_empty());
        assert!(per_model.iter().any(|m| m["group"] == "Gemini"));
        assert!(per_model.iter().any(|m| m["group"] == "Claude/GPT"));
    }

    #[test]
    fn resolves_tier_from_acp_meta_and_credits() {
        assert_eq!(
            resolve_tier(&json!({ "id": "g1-pro-tier", "name": "Google AI Pro" }), &Value::Null),
            ("g1-pro-tier".into(), "Pro".into())
        );
        assert_eq!(
            resolve_tier(&json!({ "id": "free-tier", "name": "Antigravity Free" }), &Value::Null),
            ("free-tier".into(), "Free".into())
        );
        assert_eq!(
            resolve_tier(&json!({ "id": "g1-ultra-lite-tier", "name": "Google AI Ultra" }), &Value::Null),
            ("g1-ultra-lite-tier".into(), "Ultra 5X".into())
        );
        assert_eq!(
            resolve_tier(&json!({ "id": "g1-ultra-tier", "name": "Google AI Ultra" }), &Value::Null),
            ("g1-ultra-tier".into(), "Ultra 20X".into())
        );
        assert_eq!(
            resolve_tier(&json!({ "id": "legacy-tier", "name": "Google AI Free" }), &Value::Null),
            ("Google AI Free".into(), "Free".into())
        );
        assert_eq!(
            resolve_tier(&Value::Null, &json!({ "planName": "Google AI Pro" })),
            ("Google AI Pro".into(), "Pro".into())
        );
    }
}
