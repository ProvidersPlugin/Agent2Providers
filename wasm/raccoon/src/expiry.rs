//! 积分到期时间推算：通过 `/api/web/points/v2/bills` 收入账单与同类型先到期先扣（FIFO）规则，
//! 反推每日积分及可确认的奖励积分批次到期时间与届时作废数量；缺少确定依据时保守返回 None。

use super::{credentials::Credential, network, util};
use agent2api_wasm_sdk::{json, Error, Result, Value};
use std::collections::HashSet;

pub const EPS: f64 = 1e-6;
const MAX_BILL_PAGES: usize = 3;
const BILLS_PAGE_LIMIT: &str = "100";
const DAILY_LOOKBACK_MS: i64 = 8 * 24 * 3600 * 1000;
const REWARD_COVERAGE_MS: i64 = 366 * 24 * 3600 * 1000;

#[derive(Debug, Clone, PartialEq)]
pub struct GrantBatch {
    pub grant_at: i64,
    pub expire_at: i64,
    pub points: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ExpirySlice {
    pub grant_at: i64,
    pub expire_at: i64,
    pub remain: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PoolExpiry {
    pub batches: Vec<ExpirySlice>,
    pub earliest_expire_at: i64,
    pub earliest_expire_amount: f64,
    pub unmatched_remaining: f64,
}

#[derive(Debug, Clone)]
pub struct IncomeBills {
    pub items: Vec<Value>,
    pub fetched_count: usize,
    pub pages: usize,
    pub has_more: bool,
    pub oldest_at: Option<i64>,
}

#[derive(Debug, Clone, Default)]
pub struct ExpiryEstimate {
    pub daily: Option<PoolExpiry>,
    pub reward: Option<PoolExpiry>,
    pub bill_count: usize,
    pub pages: usize,
    pub has_more: bool,
}

pub fn points_json(v: f64) -> Value {
    if !v.is_finite() {
        return json!(0);
    }
    let rounded = (v * 100.0).round() / 100.0;
    let rounded = if rounded.abs() < EPS { 0.0 } else { rounded };
    let nearest = rounded.round();
    if (rounded - nearest).abs() < EPS && nearest >= i64::MIN as f64 && nearest < i64::MAX as f64 {
        json!(nearest as i64)
    } else {
        json!(rounded)
    }
}

fn timestamp_to_ms(value: f64) -> Option<i64> {
    if !value.is_finite() || value <= 0.0 {
        return None;
    }
    let ms = if value > 1_000_000_000_000.0 {
        value.floor()
    } else if value > 1_000_000_000.0 {
        (value * 1000.0).floor()
    } else {
        return None;
    };
    (ms > 0.0 && ms < i64::MAX as f64).then_some(ms as i64)
}

pub fn parse_time_ms(value: &Value) -> Option<i64> {
    match value {
        Value::String(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return None;
            }
            if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(trimmed) {
                let ms = dt.timestamp_millis();
                return (ms > 0).then_some(ms);
            }
            if trimmed
                .bytes()
                .all(|byte| byte.is_ascii_digit() || byte == b'.')
            {
                return trimmed.parse::<f64>().ok().and_then(timestamp_to_ms);
            }
            None
        }
        Value::Number(num) => num.as_f64().and_then(timestamp_to_ms),
        _ => None,
    }
}

fn bill_timestamp_ms(item: &Value) -> Option<i64> {
    item.get("grant_at")
        .and_then(parse_time_ms)
        .or_else(|| item.get("created_at").and_then(parse_time_ms))
}

fn field_key_text(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::String(s) => s.trim().to_string(),
        other => other.to_string(),
    }
}

fn bill_dedup_key(item: &Value) -> String {
    let bill_id = item
        .get("bill_id")
        .map(field_key_text)
        .unwrap_or_default();
    if !bill_id.is_empty() {
        return format!("id:{bill_id}");
    }
    let composite = json!([
        item.get("biz_type").map(field_key_text).unwrap_or_default(),
        item.get("event_name").map(field_key_text).unwrap_or_default(),
        item.get("points").map(field_key_text).unwrap_or_default(),
        item.get("grant_at").map(field_key_text).unwrap_or_default(),
        item.get("created_at").map(field_key_text).unwrap_or_default(),
        item.get("expire_at").map(field_key_text).unwrap_or_default()
    ]);
    format!("k:{composite}")
}

fn extract_paging(data: &Value) -> (String, bool) {
    let next = data
        .get("next_cursor")
        .or_else(|| data.get("cursor"))
        .or_else(|| data.pointer("/paging/next_cursor"))
        .or_else(|| data.pointer("/paging/cursor"))
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_string();
    let has_more = data
        .get("has_more")
        .or_else(|| data.pointer("/paging/has_more"))
        .and_then(Value::as_bool)
        .unwrap_or(!next.is_empty());
    (next, has_more)
}

fn fetch_income_bills_with<F>(
    need_reward: bool,
    now: i64,
    mut fetch_page: F,
) -> Result<IncomeBills>
where
    F: FnMut(&str) -> Result<Value>,
{
    let mut cursor = String::new();
    let mut seen_cursors = HashSet::new();
    let mut seen_bills = HashSet::new();
    let mut items = Vec::new();
    let mut pages = 0usize;
    let mut has_more = false;
    let mut oldest_at: Option<i64> = None;
    let daily_cutoff = now.saturating_sub(DAILY_LOOKBACK_MS);

    for _ in 0..MAX_BILL_PAGES {
        let data = fetch_page(&cursor)?;
        let rows = data["items"]
            .as_array()
            .ok_or_else(|| Error::http(502, "积分账单缺少items"))?;
        pages += 1;

        let mut reached_daily_cutoff = false;
        for item in rows {
            if let Some(ts) = bill_timestamp_ms(item) {
                if ts < daily_cutoff {
                    reached_daily_cutoff = true;
                }
                oldest_at = Some(oldest_at.map_or(ts, |prev| prev.min(ts)));
            }
            if seen_bills.insert(bill_dedup_key(item)) {
                items.push(item.clone());
            }
        }

        let (next, more) = extract_paging(&data);
        if rows.is_empty() || !more || next.is_empty() {
            has_more = false;
            break;
        }
        if !need_reward && reached_daily_cutoff {
            has_more = more;
            break;
        }
        if pages >= MAX_BILL_PAGES {
            has_more = more;
            break;
        }
        if !seen_cursors.insert(next.clone()) {
            has_more = false;
            break;
        }
        cursor = next;
    }

    let fetched_count = items.len();
    Ok(IncomeBills {
        items,
        fetched_count,
        pages,
        has_more,
        oldest_at,
    })
}

pub fn fetch_income_bills(
    credential: &Credential,
    headers: &Value,
    need_reward: bool,
    now: i64,
) -> Result<IncomeBills> {
    fetch_income_bills_with(need_reward, now, |cursor| {
        let mut query = url::form_urlencoded::Serializer::new(String::new());
        query
            .append_pair("paging.limit", BILLS_PAGE_LIMIT)
            .append_pair("type", "income");
        if !cursor.is_empty() {
            query.append_pair("cursor", cursor);
        }
        network::request(
            "GET",
            &format!("/api/web/points/v2/bills?{}", query.finish()),
            &credential.token,
            &credential.org,
            headers.clone(),
            None,
        )
    })
}

fn earliest_valid_grant(a: i64, b: i64) -> i64 {
    match (a > 0, b > 0) {
        (true, true) => a.min(b),
        (true, false) => a,
        (false, true) => b,
        (false, false) => 0,
    }
}

pub fn estimate_pool_expiry(
    remaining: f64,
    batches: &[GrantBatch],
    now: i64,
) -> Option<PoolExpiry> {
    if !remaining.is_finite() || remaining <= EPS {
        return None;
    }
    let mut valid: Vec<GrantBatch> = batches
        .iter()
        .filter(|batch| batch.points.is_finite() && batch.points > EPS && batch.expire_at > now)
        .cloned()
        .collect();
    if valid.is_empty() {
        return None;
    }
    valid.sort_by(|a, b| {
        a.expire_at
            .cmp(&b.expire_at)
            .then_with(|| a.grant_at.cmp(&b.grant_at))
    });

    // 同类型积分按先到期先扣消耗，因此当前剩余额度留在最晚到期的批次中。
    let mut left = remaining;
    let mut kept_slices = Vec::new();
    for batch in valid.into_iter().rev() {
        if left <= EPS {
            break;
        }
        let kept = left.min(batch.points);
        left -= kept;
        if kept > EPS {
            kept_slices.push(ExpirySlice {
                grant_at: batch.grant_at,
                expire_at: batch.expire_at,
                remain: kept,
            });
        }
    }
    if kept_slices.is_empty() {
        return None;
    }
    kept_slices.sort_by(|a, b| {
        a.expire_at
            .cmp(&b.expire_at)
            .then_with(|| a.grant_at.cmp(&b.grant_at))
    });

    let mut merged: Vec<ExpirySlice> = Vec::with_capacity(kept_slices.len());
    for slice in kept_slices {
        if let Some(last) = merged
            .last_mut()
            .filter(|last| last.expire_at == slice.expire_at)
        {
            last.remain += slice.remain;
            last.grant_at = earliest_valid_grant(last.grant_at, slice.grant_at);
        } else {
            merged.push(slice);
        }
    }

    let first = &merged[0];
    let unmatched_remaining = if left > EPS { left } else { 0.0 };
    Some(PoolExpiry {
        earliest_expire_at: first.expire_at,
        earliest_expire_amount: first.remain,
        unmatched_remaining,
        batches: merged,
    })
}

fn is_daily_grant(biz_type: Option<&str>, event_name: &str) -> bool {
    biz_type == Some("daily_grant") || (biz_type.is_none() && event_name == "每日积分发放")
}

fn is_reward_grant(biz_type: Option<&str>, event_name: &str) -> bool {
    let biz_lower = biz_type.unwrap_or("").to_ascii_lowercase();
    if is_daily_grant(biz_type, event_name)
        || biz_lower == "daily_expire"
        || biz_lower.contains("monthly")
        || biz_lower.contains("topup")
        || biz_lower.contains("enterprise")
    {
        return false;
    }
    const REWARD_BIZ_KEYWORDS: &[&str] = &[
        "reward",
        "bonus",
        "gift",
        "invite",
        "activity",
        "new_user",
        "onboarding",
        "register",
    ];
    const REWARD_NAME_KEYWORDS: &[&str] = &["奖励", "新人", "邀请", "活动", "首次", "礼包"];
    REWARD_BIZ_KEYWORDS
        .iter()
        .any(|keyword| biz_lower.contains(keyword))
        || REWARD_NAME_KEYWORDS
            .iter()
            .any(|keyword| event_name.contains(keyword))
}

pub fn estimate_from_bills(
    bills: &IncomeBills,
    daily_remaining: f64,
    reward_remaining: f64,
    now: i64,
) -> ExpiryEstimate {
    let mut daily_batches = Vec::new();
    let mut reward_batches = Vec::new();
    let mut reward_sum = 0.0;

    for item in &bills.items {
        let Some(points) = util::number(&item["points"]).filter(|v| *v > EPS) else {
            continue;
        };
        let Some(expire_at) = item
            .get("expire_at")
            .and_then(parse_time_ms)
            .filter(|ts| *ts > now)
        else {
            continue;
        };
        let biz_type = item["biz_type"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let event_name = item["event_name"].as_str().map(str::trim).unwrap_or("");
        let grant_at = bill_timestamp_ms(item).unwrap_or(0);
        let batch = GrantBatch {
            grant_at,
            expire_at,
            points,
        };
        if is_daily_grant(biz_type, event_name) {
            daily_batches.push(batch);
        } else if is_reward_grant(biz_type, event_name) {
            reward_sum += points;
            reward_batches.push(batch);
        }
    }

    let daily = estimate_pool_expiry(daily_remaining, &daily_batches, now);
    let reward_covered = bills
        .oldest_at
        .is_some_and(|oldest| now.saturating_sub(oldest) > REWARD_COVERAGE_MS);
    let reward_enabled =
        !bills.has_more || (reward_covered && reward_sum + EPS >= reward_remaining);
    let reward = if reward_enabled {
        estimate_pool_expiry(reward_remaining, &reward_batches, now)
    } else {
        None
    };

    ExpiryEstimate {
        daily,
        reward,
        bill_count: bills.fetched_count,
        pages: bills.pages,
        has_more: bills.has_more,
    }
}

pub fn fetch_and_estimate(
    credential: &Credential,
    headers: &Value,
    daily_remaining: f64,
    reward_remaining: f64,
    now: i64,
) -> Result<ExpiryEstimate> {
    let need_reward = reward_remaining.is_finite() && reward_remaining > EPS;
    let bills = fetch_income_bills(credential, headers, need_reward, now)?;
    Ok(estimate_from_bills(&bills, daily_remaining, reward_remaining, now))
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY_MS: i64 = 24 * 3600 * 1000;
    const NOW: i64 = 1_760_000_000_000;

    fn bill(
        id: &str,
        biz_type: &str,
        event_name: &str,
        points: f64,
        grant_at_ms: i64,
        expire_at_ms: i64,
    ) -> Value {
        json!({
            "bill_id": id,
            "biz_type": biz_type,
            "event_name": event_name,
            "points": points,
            "grant_at": grant_at_ms,
            "created_at": grant_at_ms,
            "expire_at": expire_at_ms
        })
    }

    #[test]
    fn fifo_consumes_earliest_batch_and_half_of_second() {
        let batches = vec![
            GrantBatch {
                grant_at: NOW - 3 * DAY_MS,
                expire_at: NOW + DAY_MS,
                points: 100.0,
            },
            GrantBatch {
                grant_at: NOW - 2 * DAY_MS,
                expire_at: NOW + 2 * DAY_MS,
                points: 100.0,
            },
            GrantBatch {
                grant_at: NOW - DAY_MS,
                expire_at: NOW + 3 * DAY_MS,
                points: 100.0,
            },
        ];
        // 300 总额消耗掉第 1 批（100）+ 第 2 批一半（50），剩余 150
        let pool = estimate_pool_expiry(150.0, &batches, NOW).expect("应推算出到期信息");
        assert_eq!(pool.earliest_expire_at, NOW + 2 * DAY_MS);
        assert!((pool.earliest_expire_amount - 50.0).abs() < EPS);
        assert_eq!(pool.unmatched_remaining, 0.0);
        assert_eq!(pool.batches.len(), 2);
        assert_eq!(pool.batches[0].expire_at, NOW + 2 * DAY_MS);
        assert!((pool.batches[0].remain - 50.0).abs() < EPS);
        assert_eq!(pool.batches[1].expire_at, NOW + 3 * DAY_MS);
        assert!((pool.batches[1].remain - 100.0).abs() < EPS);
    }

    #[test]
    fn filters_expired_batches_and_returns_none_for_zero_remaining() {
        let batches = vec![
            GrantBatch {
                grant_at: NOW - 10 * DAY_MS,
                expire_at: NOW - DAY_MS,
                points: 200.0,
            },
            GrantBatch {
                grant_at: NOW - 9 * DAY_MS,
                expire_at: NOW,
                points: 100.0,
            },
            GrantBatch {
                grant_at: NOW - DAY_MS,
                expire_at: NOW + 5 * DAY_MS,
                points: 80.0,
            },
        ];
        assert!(estimate_pool_expiry(0.0, &batches, NOW).is_none());
        assert!(estimate_pool_expiry(-5.0, &batches, NOW).is_none());

        let pool = estimate_pool_expiry(60.0, &batches, NOW).expect("应保留未过期批次");
        assert_eq!(pool.earliest_expire_at, NOW + 5 * DAY_MS);
        assert!((pool.earliest_expire_amount - 60.0).abs() < EPS);
        assert_eq!(pool.batches.len(), 1);
    }

    #[test]
    fn splits_unmatched_remaining_without_fabricating_expiry() {
        let batches = vec![GrantBatch {
            grant_at: NOW - DAY_MS,
            expire_at: NOW + 4 * DAY_MS,
            points: 50.0,
        }];
        let pool = estimate_pool_expiry(120.5, &batches, NOW).expect("应返回已确认批次与差额");
        assert_eq!(pool.earliest_expire_at, NOW + 4 * DAY_MS);
        assert!((pool.earliest_expire_amount - 50.0).abs() < EPS);
        assert!((pool.unmatched_remaining - 70.5).abs() < EPS);
        assert_eq!(pool.batches.len(), 1);
    }

    #[test]
    fn deduplicates_bills_and_merges_same_expire_at() {
        let mut call_count = 0usize;
        let bills = fetch_income_bills_with(false, NOW, |cursor| {
            call_count += 1;
            if cursor.is_empty() {
                Ok(json!({
                    "items": [
                        bill("b1", "daily_grant", "每日积分发放", 100.0, NOW - 2 * DAY_MS, NOW + 5 * DAY_MS),
                        bill("b1", "daily_grant", "每日积分发放", 100.0, NOW - 2 * DAY_MS, NOW + 5 * DAY_MS),
                        bill("b2", "daily_grant", "每日积分发放", 50.0, NOW - DAY_MS, NOW + 5 * DAY_MS)
                    ],
                    "has_more": false,
                    "next_cursor": ""
                }))
            } else {
                panic!("不应继续翻页");
            }
        })
        .expect("拉取账单应成功");

        assert_eq!(call_count, 1);
        assert_eq!(bills.fetched_count, 2);
        let estimate = estimate_from_bills(&bills, 120.0, 0.0, NOW);
        let daily = estimate.daily.expect("应合并同 expire_at 批次");
        assert_eq!(daily.batches.len(), 1);
        assert_eq!(daily.earliest_expire_at, NOW + 5 * DAY_MS);
        assert!((daily.earliest_expire_amount - 120.0).abs() < EPS);
        assert_eq!(daily.batches[0].grant_at, NOW - 2 * DAY_MS);
    }

    #[test]
    fn stops_daily_pagination_after_eight_day_cutoff() {
        let mut cursors = Vec::new();
        let bills = fetch_income_bills_with(false, NOW, |cursor| {
            cursors.push(cursor.to_string());
            if cursor.is_empty() {
                Ok(json!({
                    "items": [
                        bill("b1", "daily_grant", "每日积分发放", 100.0, NOW - 9 * DAY_MS, NOW + 2 * DAY_MS)
                    ],
                    "paging": { "has_more": true, "next_cursor": "c2" }
                }))
            } else {
                panic!("!need_reward 且已见早于 8 天前记录时应停止翻页");
            }
        })
        .expect("拉取账单应成功");

        assert_eq!(cursors, vec![""]);
        assert_eq!(bills.pages, 1);
        assert!(bills.has_more);
    }

    #[test]
    fn reward_expiry_requires_complete_bills_or_366_day_coverage() {
        // 账单被截断且未覆盖 366 天：保守返回 None
        let truncated_recent = IncomeBills {
            items: vec![bill(
                "r1",
                "onboarding_reward",
                "新人奖励",
                200.0,
                NOW - 30 * DAY_MS,
                NOW + 60 * DAY_MS,
            )],
            fetched_count: 1,
            pages: 3,
            has_more: true,
            oldest_at: Some(NOW - 30 * DAY_MS),
        };
        assert!(estimate_from_bills(&truncated_recent, 0.0, 150.0, NOW)
            .reward
            .is_none());

        // 账单未截断：正常推算
        let complete = IncomeBills {
            has_more: false,
            ..truncated_recent.clone()
        };
        let reward = estimate_from_bills(&complete, 0.0, 150.0, NOW)
            .reward
            .expect("完整账单应推算奖励积分到期");
        assert_eq!(reward.earliest_expire_at, NOW + 60 * DAY_MS);
        assert!((reward.earliest_expire_amount - 150.0).abs() < EPS);

        // 账单截断但覆盖超过 366 天且奖励入账总和足以覆盖余额：允许推算
        let truncated_covered = IncomeBills {
            items: vec![
                bill(
                    "r1",
                    "invite_reward",
                    "邀请奖励",
                    100.0,
                    NOW - 400 * DAY_MS,
                    NOW + 10 * DAY_MS,
                ),
                bill(
                    "r2",
                    "bonus",
                    "活动礼包",
                    100.0,
                    NOW - 10 * DAY_MS,
                    NOW + 90 * DAY_MS,
                ),
            ],
            fetched_count: 2,
            pages: 3,
            has_more: true,
            oldest_at: Some(NOW - 400 * DAY_MS),
        };
        let reward_covered = estimate_from_bills(&truncated_covered, 0.0, 120.0, NOW)
            .reward
            .expect("覆盖超过 366 天且总额足够时应推算");
        assert_eq!(reward_covered.earliest_expire_at, NOW + 10 * DAY_MS);
        assert!((reward_covered.earliest_expire_amount - 20.0).abs() < EPS);

        // 排除 monthly/topup/enterprise/daily_expire，且账单总和不足余额时不启算
        let excluded_and_short = IncomeBills {
            items: vec![
                bill(
                    "m1",
                    "monthly_grant",
                    "会员奖励",
                    500.0,
                    NOW - 400 * DAY_MS,
                    NOW + 20 * DAY_MS,
                ),
                bill(
                    "t1",
                    "topup_bonus",
                    "充值活动奖励",
                    500.0,
                    NOW - 5 * DAY_MS,
                    NOW + 20 * DAY_MS,
                ),
                bill(
                    "r1",
                    "activity_reward",
                    "活动奖励",
                    80.0,
                    NOW - 5 * DAY_MS,
                    NOW + 20 * DAY_MS,
                ),
            ],
            fetched_count: 3,
            pages: 3,
            has_more: true,
            oldest_at: Some(NOW - 400 * DAY_MS),
        };
        assert!(estimate_from_bills(&excluded_and_short, 0.0, 100.0, NOW)
            .reward
            .is_none());
    }

    #[test]
    fn parses_valid_timestamps_and_rejects_invalid_values() {
        let rfc = parse_time_ms(&json!("2026-05-01T08:00:00+08:00")).expect("应解析 RFC3339");
        assert_eq!(
            rfc,
            chrono::DateTime::parse_from_rfc3339("2026-05-01T00:00:00Z")
                .unwrap()
                .timestamp_millis()
        );
        assert_eq!(
            parse_time_ms(&json!(1_760_000_000)),
            Some(1_760_000_000_000)
        );
        assert_eq!(
            parse_time_ms(&json!(1_760_000_000_123_i64)),
            Some(1_760_000_000_123)
        );
        assert_eq!(
            parse_time_ms(&json!("1760000000")),
            Some(1_760_000_000_000)
        );
        assert!(parse_time_ms(&json!(0)).is_none());
        assert!(parse_time_ms(&json!(-1_760_000_000)).is_none());
        assert!(parse_time_ms(&json!(12_345)).is_none());
        assert!(parse_time_ms(&json!("2026-05-01")).is_none());
        assert!(parse_time_ms(&json!("invalid")).is_none());
        assert!(parse_time_ms(&Value::Null).is_none());
    }

    #[test]
    fn points_json_formats_integers_and_decimals() {
        assert_eq!(points_json(100.0), json!(100));
        assert_eq!(points_json(100.000_000_4), json!(100));
        assert_eq!(points_json(12.345), json!(12.35));
        assert_eq!(points_json(12.5), json!(12.5));
        assert_eq!(points_json(-0.0), json!(0));
    }
}
