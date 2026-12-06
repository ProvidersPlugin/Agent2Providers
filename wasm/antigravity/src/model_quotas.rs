//! 逐模型配额明细解析：将账号模型目录映射到 `agy usage --json` 返回的分组窗口，
//! 与原界面「模型配额（N）」双页签弹层和分组悬浮提示保持 1:1 一致。

use super::{argon, tiers, usage_windows, util};
use agent2api_wasm_sdk::{json, Value};
use std::collections::HashMap;

#[derive(Clone)]
pub struct BucketReading {
    pub window: String,
    pub fraction: f64,
    pub reset_at: Option<i64>,
}

#[derive(Clone)]
pub struct GroupReading {
    pub name: String,
    pub dedicated: Option<&'static str>,
    pub third_party: bool,
    pub bucket_5h: Option<BucketReading>,
    pub bucket_weekly: Option<BucketReading>,
    pub first_bucket: Option<BucketReading>,
}

pub fn collect_groups(summary: Option<&Value>) -> Vec<GroupReading> {
    let mut out = Vec::new();
    let Some(groups) = summary.and_then(|s| s["groups"].as_array()) else {
        return out;
    };
    for group in groups {
        let mut name =
            usage_windows::group_name(&util::text(group, &["displayName", "display_name", "name"]));
        let mut dedicated = None;
        let mut bucket_5h = None;
        let mut bucket_weekly = None;
        let mut first_bucket = None;

        for bucket in group["buckets"].as_array().into_iter().flatten() {
            if dedicated.is_none() {
                dedicated = argon::dedicated_token(group, bucket);
            }
            let Some(fraction) = util::bucket_fraction(bucket) else {
                continue;
            };
            if !fraction.is_finite() {
                continue;
            }
            let reset = util::rfc3339(&util::text(bucket, &["resetTime", "reset_time"]));
            let window = usage_windows::window_code(bucket);
            let reading = BucketReading {
                window: window.clone(),
                fraction,
                reset_at: reset,
            };
            if first_bucket.is_none() {
                first_bucket = Some(reading.clone());
            }
            if window == "5h" && bucket_5h.is_none() {
                bucket_5h = Some(reading);
            } else if window == "weekly" && bucket_weekly.is_none() {
                bucket_weekly = Some(reading);
            }
        }

        let bucket_is_3p = group["buckets"].as_array().into_iter().flatten().any(|b| {
            let bid = util::text(b, &["bucketId", "bucket_id", "id"]).to_ascii_lowercase();
            bid.starts_with("3p-") || bid.contains("claude") || bid.contains("gpt")
        });
        if name.is_empty() {
            if dedicated == Some("argon") {
                name = "Gemini 4 Argon".into();
            } else if bucket_is_3p {
                name = "Claude/GPT".into();
            } else {
                name = "Gemini".into();
            }
        }
        let lower_name = name.to_ascii_lowercase();
        let third_party = dedicated.is_none()
            && (lower_name.contains("claude") || lower_name.contains("gpt") || lower_name.contains("3p") || bucket_is_3p);
        out.push(GroupReading {
            name,
            dedicated,
            third_party,
            bucket_5h,
            bucket_weekly,
            first_bucket,
        });
    }
    out
}

fn bottleneck(group: &GroupReading) -> Option<BucketReading> {
    match (&group.bucket_5h, &group.bucket_weekly) {
        (Some(h), Some(w)) => {
            if w.fraction <= 0.001 || w.fraction < h.fraction {
                Some(w.clone())
            } else if h.fraction < w.fraction {
                Some(h.clone())
            } else if w.reset_at.is_some() {
                Some(w.clone())
            } else {
                Some(h.clone())
            }
        }
        (Some(h), None) => Some(h.clone()),
        (None, Some(w)) => Some(w.clone()),
        (None, None) => group.first_bucket.clone(),
    }
}

fn match_group<'a>(id_lower: &str, groups: &'a [GroupReading]) -> Option<&'a GroupReading> {
    let model_token = ["argon", "carbon", "hydrogen"]
        .into_iter()
        .find(|tok| id_lower.contains(tok));
    if let Some(tok) = model_token {
        if let Some(dedicated) = groups.iter().find(|g| g.dedicated == Some(tok)) {
            return Some(dedicated);
        }
    }
    let third = model_token.is_none()
        && (id_lower.starts_with("claude") || id_lower.starts_with("gpt"));
    if third {
        return groups.iter().find(|g| g.third_party && g.dedicated.is_none());
    }
    groups
        .iter()
        .find(|g| {
            !g.third_party
                && g.dedicated.is_none()
                && (g.name.to_ascii_lowercase().contains("gemini") || !g.name.is_empty())
        })
        .or_else(|| groups.iter().find(|g| !g.third_party && g.dedicated.is_none()))
}

fn fallback_group_name(id_lower: &str) -> &'static str {
    if id_lower.contains("argon") {
        "Gemini 4 Argon"
    } else if id_lower.starts_with("claude") || id_lower.starts_with("gpt") {
        "Claude/GPT"
    } else {
        "Gemini"
    }
}

fn category_rank(id_lower: &str) -> u8 {
    if id_lower.starts_with("gemini-4") {
        0
    } else if id_lower.starts_with("gemini-3.8") || id_lower.starts_with("gemini-3.9") {
        1
    } else if id_lower.starts_with("gemini-3.1-pro") {
        2
    } else if id_lower.starts_with("gemini-") {
        4
    } else if id_lower.starts_with("claude-") && id_lower.contains("-5-") {
        5
    } else if id_lower.starts_with("claude-") {
        6
    } else {
        7
    }
}

fn round_percent(fraction: f64) -> f64 {
    (fraction.clamp(0.0, 1.0) * 10_000.0).round() / 100.0
}

fn format_view(percent: Option<f64>) -> String {
    match percent {
        Some(value) => format!("剩 {}%", usage_windows::percent_text(value)),
        None => "—".into(),
    }
}

pub fn build_from_catalog(catalog: &[Value], groups: &[GroupReading]) -> Vec<Value> {
    if groups.is_empty() {
        return Vec::new();
    }
    struct Entry {
        id: String,
        name: String,
        row: Value,
    }
    let mut base_counts: HashMap<String, usize> = HashMap::new();
    let mut raw_entries = Vec::new();

    for model in catalog {
        let Some(id) = model["id"].as_str().map(str::trim).filter(|s| !s.is_empty()) else {
            continue;
        };
        let lower = id.to_ascii_lowercase();
        if lower.contains("image") || lower.starts_with("imagen-") {
            continue;
        }
        let label = util::text(model, &["name", "displayName", "display_name"]);
        let label = if label.is_empty() { id.to_string() } else { label };
        let (max_id_base, _) = tiers::strip_effort_id(id, true);
        *base_counts.entry(max_id_base.to_ascii_lowercase()).or_insert(0) += 1;

        let matched = match_group(&lower, groups);
        let group_name = matched
            .map(|g| g.name.as_str())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| fallback_group_name(&lower));
        let bucket = matched.and_then(bottleneck);
        let frac = bucket.as_ref().map(|b| b.fraction);
        let pct = frac.map(round_percent);
        let window = bucket.as_ref().map(|b| b.window.as_str()).unwrap_or("");
        let mut row = json!({
            "id": id,
            "name": label,
            "group": group_name,
            "window": window,
            "remainingPercent": pct,
            "view": format_view(pct),
        });
        if let Some(p) = pct {
            row["groupPercent"] = json!(p);
        }
        if let Some(at) = bucket
            .as_ref()
            .and_then(|b| b.reset_at)
            .filter(|_| frac.is_some_and(|f| f < 1.0))
        {
            row["resetsAt"] = json!(at);
        }
        if model["supports_thinking"].as_bool() == Some(true)
            || model["supportsThinking"].as_bool() == Some(true)
        {
            row["supportsThinking"] = json!(true);
        }
        if model["supports_images"].as_bool() == Some(true)
            || model["supportsImages"].as_bool() == Some(true)
        {
            row["supportsImages"] = json!(true);
        }
        raw_entries.push(Entry {
            id: id.to_string(),
            name: label,
            row,
        });
    }

    if let Some(argon_group) = groups.iter().find(|g| g.dedicated == Some("argon")) {
        if !raw_entries
            .iter()
            .any(|item| item.id.to_ascii_lowercase().contains("argon"))
        {
            let bucket = bottleneck(argon_group);
            let frac = bucket.as_ref().map(|b| b.fraction);
            let pct = frac.map(round_percent);
            let window = bucket.as_ref().map(|b| b.window.as_str()).unwrap_or("");
            let mut row = json!({
                "id": "gemini-4-argon",
                "name": "Gemini 4 Argon",
                "group": if argon_group.name.is_empty() { "Gemini 4 Argon" } else { argon_group.name.as_str() },
                "window": window,
                "remainingPercent": pct,
                "view": format_view(pct),
                "supportsThinking": true,
                "supportsImages": true,
            });
            if let Some(p) = pct {
                row["groupPercent"] = json!(p);
            }
            if let Some(at) = bucket
                .as_ref()
                .and_then(|b| b.reset_at)
                .filter(|_| frac.is_some_and(|f| f < 1.0))
            {
                row["resetsAt"] = json!(at);
            }
            raw_entries.push(Entry {
                id: "gemini-4-argon".into(),
                name: "Gemini 4 Argon".into(),
                row,
            });
        }
    }

    let mut collapsed: Vec<(String, Value)> = Vec::new();
    let mut seen: HashMap<String, usize> = HashMap::new();
    for mut item in raw_entries {
        let (max_id_base, _) = tiers::strip_effort_id(&item.id, true);
        let (_, had_paren) = tiers::strip_parenthesized_effort(&item.name);
        let allow_max = had_paren
            || base_counts
                .get(&max_id_base.to_ascii_lowercase())
                .copied()
                .unwrap_or(0)
                > 1;
        let (base_id, level_opt) = tiers::strip_effort_id(&item.id, allow_max);
        let id_stripped = level_opt.is_some();
        let (base_name, _) = tiers::strip_effort_name(&item.name, allow_max || id_stripped);
        let final_name = if item.name.eq_ignore_ascii_case(&item.id) {
            base_id.to_string()
        } else {
            base_name.to_string()
        };
        let base_lower = base_id.to_ascii_lowercase();
        if seen.contains_key(&base_lower) {
            continue;
        }
        item.row["id"] = json!(base_id);
        item.row["name"] = json!(final_name);
        seen.insert(base_lower.clone(), collapsed.len());
        collapsed.push((base_lower, item.row));
    }

    collapsed.sort_by(|a, b| {
        category_rank(&a.0)
            .cmp(&category_rank(&b.0))
            .then_with(|| a.0.cmp(&b.0))
    });
    collapsed.into_iter().map(|(_, row)| row).collect()
}
