//! 签到前后积分余额与收入流水核对：屏蔽登录活跃/活动福利流水，仅统计新增签到积分入账。
use super::{account, checkin_card, client, promotion, util, wallets};
use agent2api_wasm_sdk::{self as sdk, json, Error, Result, Value};
use std::collections::BTreeMap;

#[derive(Clone, Debug)]
pub struct IncomeSnapshot {
    pub counts: BTreeMap<String, usize>,
    pub entries: Vec<Value>,
    pub complete: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CreditObservation {
    Confirmed { observed_points: i64 },
    NotObserved,
    Unavailable,
}

fn is_fatal_error(error: &Error) -> bool {
    error.code.as_deref() == Some("forbidden")
        || error.status == Some(401)
        || error.upstream_code.is_some_and(client::auth_code)
        || error.upstream_code == Some(410_004)
}

fn ensure_same(snapshot: &account::Snapshot, msg: &str) -> Result<()> {
    if !account::same(snapshot, &account::read()?) {
        return Err(Error::http(409, msg));
    }
    Ok(())
}

pub fn read_balance(secret: &Value) -> Result<Option<f64>> {
    match wallets::query(&account::access(secret)) {
        Ok(value) => Ok(util::number(&value["totalBalance"])),
        Err(error) if is_fatal_error(&error) => Err(error),
        Err(_) => Ok(None),
    }
}

pub fn read_income_snapshot(secret: &Value, today: &str) -> Result<Option<IncomeSnapshot>> {
    match promotion::fetch_income_entries(secret) {
        Ok(entries) => Ok(Some(snapshot_income(&entries, today))),
        Err(error) if is_fatal_error(&error) => Err(error),
        Err(_) => Ok(None),
    }
}

fn entry_fingerprint(entry: &Value) -> String {
    for key in ["id", "ledger_id", "entry_id", "transaction_id", "biz_id"] {
        let id = util::scalar(&entry[key]);
        if !id.is_empty() {
            return format!("id:{id}");
        }
    }
    util::hash(
        &json!([
            entry["wallet_id"],
            entry["amount"],
            entry["description"],
            entry["mutation_type"],
            entry["created_at"],
            entry["wallet_expires_at"],
            entry["metadata"],
        ])
        .to_string(),
    )
}

fn is_non_campaign_income(entry: &Value) -> Option<i64> {
    if promotion::is_reward(entry) {
        return None;
    }
    let mutation = util::text(entry, &["mutation_type"]).to_ascii_lowercase();
    if matches!(mutation.as_str(), "debit" | "expire") {
        return None;
    }
    checkin_card::positive_points(&entry["amount"])
}

pub fn snapshot_income(entries: &[Value], today: &str) -> IncomeSnapshot {
    let mut counts = BTreeMap::new();
    for entry in entries {
        if is_non_campaign_income(entry).is_some() {
            *counts.entry(entry_fingerprint(entry)).or_insert(0) += 1;
        }
    }
    let complete = entries.len() < 50
        || entries
            .last()
            .and_then(|entry| entry["metadata"]["grant_date"].as_str())
            .is_some_and(|date| date < today);
    IncomeSnapshot {
        counts,
        entries: entries.to_vec(),
        complete,
    }
}

pub fn diff_income_points(before: &BTreeMap<String, usize>, after_entries: &[Value]) -> i64 {
    let mut remaining = before.clone();
    let mut gained = 0_i64;
    for entry in after_entries {
        let Some(amount) = is_non_campaign_income(entry) else {
            continue;
        };
        let key = entry_fingerprint(entry);
        if let Some(count) = remaining.get_mut(&key) {
            if *count > 0 {
                *count -= 1;
                continue;
            }
        }
        gained = gained.saturating_add(amount);
    }
    gained
}

pub fn observe_credit_arrival(
    snapshot: &account::Snapshot,
    today: &str,
    before_balance: Option<f64>,
    before_income: Option<&IncomeSnapshot>,
) -> Result<CreditObservation> {
    if before_balance.is_none() && before_income.is_none() {
        return Ok(CreditObservation::Unavailable);
    }
    let mut any_readable = false;
    let mut ledger_incomplete_only = false;
    for attempt in 0..2 {
        sdk::sleep(if attempt == 0 { 1200 } else { 1500 })?;
        ensure_same(snapshot, "AutoClaw 账号已变化，已中止积分核对")?;
        let after_balance = read_balance(&snapshot.secret)?;
        let after_entries = match promotion::fetch_income_entries(&snapshot.secret) {
            Ok(entries) => Some(entries),
            Err(error) if is_fatal_error(&error) => return Err(error),
            Err(_) => None,
        };
        let ledger_gain = before_income
            .zip(after_entries.as_deref())
            .map(|(before, entries)| diff_income_points(&before.counts, entries))
            .unwrap_or(0);
        let balance_gain = before_balance
            .zip(after_balance)
            .map(|(before, after)| after - before)
            .filter(|delta| delta.is_finite() && *delta > 0.001)
            .map(|delta| delta.round() as i64)
            .unwrap_or(0);
        if ledger_gain > 0 {
            return Ok(CreditObservation::Confirmed {
                observed_points: ledger_gain,
            });
        }
        if balance_gain > 0 {
            return Ok(CreditObservation::Confirmed {
                observed_points: balance_gain,
            });
        }
        let balance_checked = before_balance.is_some() && after_balance.is_some();
        let ledger_checked = before_income.is_some() && after_entries.is_some();
        let ledger_complete = after_entries
            .as_deref()
            .is_some_and(|entries| snapshot_income(entries, today).complete);
        any_readable |= balance_checked || ledger_checked;
        ledger_incomplete_only = !balance_checked && ledger_checked && !ledger_complete;
        if !balance_checked && !ledger_checked {
            break;
        }
    }
    if !any_readable || ledger_incomplete_only {
        Ok(CreditObservation::Unavailable)
    } else {
        Ok(CreditObservation::NotObserved)
    }
}

pub fn check_watch_gain(
    watch: &Value,
    current_balance: Option<f64>,
    current_income: Option<&IncomeSnapshot>,
) -> Option<i64> {
    if let (Some(before_map), Some(after)) = (watch["beforeCounts"].as_object(), current_income) {
        let mut before = BTreeMap::new();
        for (k, v) in before_map {
            if let Some(count) = v.as_u64() {
                before.insert(k.clone(), count as usize);
            }
        }
        let ledger_gain = diff_income_points(&before, &after.entries);
        if ledger_gain > 0 {
            return Some(ledger_gain);
        }
    }
    util::number(&watch["beforeBalance"])
        .zip(current_balance)
        .map(|(before, after)| after - before)
        .filter(|delta| delta.is_finite() && *delta > 0.001)
        .map(|delta| delta.round() as i64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diffs_new_checkin_income_while_ignoring_campaign_rewards() {
        let before_entries = vec![
            json!({ "id": "1", "amount": 5000, "description": "AutoClaw 用户登录奖励", "metadata": { "event_type": "autoclaw_user_active_20261201", "grant_date": "2026-12-01" } }),
            json!({ "id": "2", "amount": 300, "description": "每日签到奖励", "metadata": { "grant_date": "2026-11-30" } }),
        ];
        let after_entries = vec![
            json!({ "id": "4", "amount": 400, "description": "每日签到", "metadata": { "grant_date": "2026-12-01" } }),
            json!({ "id": "3", "amount": 300, "description": "每日签到奖励", "metadata": { "grant_date": "2026-12-01" } }),
            json!({ "id": "5", "amount": 4000, "description": "AutoClaw Weekly Perks", "metadata": { "event_type": "autoclaw_weekly_perks_20261201", "grant_date": "2026-12-01" } }),
            json!({ "id": "1", "amount": 5000, "description": "AutoClaw 用户登录奖励", "metadata": { "event_type": "autoclaw_user_active_20261201", "grant_date": "2026-12-01" } }),
            json!({ "id": "2", "amount": 300, "description": "每日签到奖励", "metadata": { "grant_date": "2026-11-30" } }),
        ];
        let snap = snapshot_income(&before_entries, "2026-12-01");
        assert_eq!(diff_income_points(&snap.counts, &after_entries), 700);
    }
}
