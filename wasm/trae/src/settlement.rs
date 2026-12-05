//! Per-turn commercial usage recovery and fail-closed bill-to-SSE matching.

use super::{client, credentials, endpoints, headers, util};
use agent2api_wasm_sdk::{self as sdk, json, Value};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Bill {
    prompt: i64,
    completion: i64,
    cache_read: i64,
    cache_write: i64,
}

fn settled(payload: &Value) -> Option<Bill> {
    let data = payload
        .get("data")
        .filter(|value| value.is_object())
        .unwrap_or(payload);
    if data
        .get("code")
        .and_then(util::integer)
        .is_some_and(|code| code != 0)
    {
        return None;
    }
    let bill = data
        .get("user_usage_group_by_session")
        .or_else(|| data.get("userUsageGroupBySession"))
        .unwrap_or(data);
    let info = bill
        .get("extra_info")
        .or_else(|| bill.get("extraInfo"))?
        .as_object()?;
    let number = |keys: &[&str]| {
        keys.iter()
            .find_map(|key| util::integer(&info[*key]))
            .filter(|number| *number >= 0)
    };
    let prompt = number(&["input_token", "inputToken"])?;
    let completion = number(&["output_token", "outputToken"])?;
    let cache_read = number(&["cache_read_token", "cacheReadToken"])?;
    let cache_write = number(&["cache_write_token", "cacheWriteToken"]).unwrap_or(0);
    (prompt > 0).then_some(Bill {
        prompt,
        completion,
        cache_read,
        cache_write,
    })
}

fn apply(usage: &Value, bill: Bill) -> Option<Value> {
    let prompt = util::integer(&usage["prompt_tokens"]).filter(|number| *number > 0)?;
    let completion = util::integer(&usage["completion_tokens"])?;
    if bill.prompt != prompt
        || bill.completion != completion
        || bill.cache_read.saturating_add(bill.cache_write) > bill.prompt
    {
        return None;
    }
    let mut enriched = usage.clone();
    if bill.cache_read > 0 || bill.cache_write > 0 {
        if let Some(fields) = enriched.as_object_mut() {
            fields.remove("magpie_cache_unknown");
        }
    }
    if !enriched["prompt_tokens_details"].is_object() {
        enriched["prompt_tokens_details"] = json!({});
    }
    enriched["prompt_tokens_details"]["cached_tokens"] = json!(bill.cache_read);
    enriched["prompt_tokens_details"]["cache_write_tokens"] = json!(bill.cache_write);
    if let Some(fields) = enriched.as_object_mut() {
        // Nested cached_tokens has precedence in sub2api; remove stale zero aliases.
        for key in [
            "cache_read_input_tokens",
            "cache_creation_input_tokens",
            "cached_tokens",
            "prompt_cache_hit_tokens",
        ] {
            fields.remove(key);
        }
    }
    let explicit_zero = [
        "/prompt_tokens_details/cached_tokens",
        "/prompt_tokens_details/cache_write_tokens",
    ]
    .iter()
    .any(|path| usage.pointer(path).and_then(util::integer) == Some(0));
    if explicit_zero {
        if let Some(fields) = enriched.as_object_mut() {
            fields.insert("magpie_cache_unknown".into(), Value::Bool(true));
        }
    }
    let explicit_zero = [
        "/prompt_tokens_details/cached_tokens",
        "/prompt_tokens_details/cache_write_tokens",
    ]
    .iter()
    .any(|path| usage.pointer(path).and_then(util::integer) == Some(0));
    if explicit_zero {
        if let Some(fields) = enriched.as_object_mut() {
            fields.insert("magpie_cache_unknown".into(), Value::Bool(true));
        }
    }
    Some(enriched)
}

fn settle_with(turn_id: &str, mut lookup: impl FnMut(&str, u64) -> Option<Value>) -> Option<Bill> {
    for delay in [0, 250, 750, 1000] {
        if delay > 0 && sdk::sleep(delay).is_err() {
            return None;
        }
        let Some(payload) = lookup(turn_id, if delay >= 750 { 250 } else { 2_000 }) else {
            continue;
        };
        let data = payload
            .get("data")
            .filter(|value| value.is_object())
            .unwrap_or(&payload);
        if data
            .get("code")
            .and_then(util::integer)
            .is_some_and(|code| code != 0)
        {
            return None;
        }
        if let Some(bill) = settled(&payload) {
            return Some(bill);
        }
    }
    None
}

pub fn recover(secret: &Value, turn_id: &str, original: &Value) -> Value {
    if turn_id.is_empty()
        || turn_id.len() > 128
        || !original.is_object()
        || (original
            .pointer("/prompt_tokens_details/cached_tokens")
            .and_then(util::integer)
            .unwrap_or(0)
            > 0
            && original
                .pointer("/prompt_tokens_details/cache_write_tokens")
                .and_then(util::integer)
                .unwrap_or(0)
                > 0)
    {
        return original.clone();
    }
    let token = credentials::token(secret);
    let Ok(token) = token else {
        return original.clone();
    };
    let bill = settle_with(turn_id, |turn_id, timeout| {
        let reply = client::post_timeout(
            &format!("{}{}", endpoints::BILLING, endpoints::SESSION_USAGE),
            headers::settlement(&token),
            &json!({"session_id": turn_id}),
            timeout,
        )
        .ok()?;
        if !(200..300).contains(&reply.status) {
            return None;
        }
        reply.accepted().ok()
    });
    bill.and_then(|bill| apply(original, bill))
        .unwrap_or_else(|| original.clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn usage() -> Value {
        json!({
            "prompt_tokens": 10043,
            "completion_tokens": 50,
            "total_tokens": 10093,
            "cache_read_input_tokens": 0,
            "cache_creation_input_tokens": 0,
            "magpie_cache_unknown": true
        })
    }

    fn bill(prompt: i64, completion: i64, cache_read: i64, cache_write: i64) -> Value {
        json!({"data": {"user_usage_group_by_session": {
            "extra_info": {"input_token": prompt, "output_token": completion,
                "cache_read_token": cache_read, "cache_write_token": cache_write},
            "credits_float": 0.02
        }}})
    }

    #[test]
    fn rejects_conversation_totals_instead_of_double_billing() {
        let payload = bill(20086, 83, 9984, 0);
        let bill = settled(&payload).expect("settled fixture");
        assert_eq!(apply(&usage(), bill), None);
    }

    #[test]
    fn recovers_cache_and_removes_stale_zero_aliases() {
        let payload = bill(10043, 50, 9984, 0);
        let bill = settled(&payload).expect("settled fixture");
        let enriched = apply(&usage(), bill).expect("matching turn");
        assert_eq!(enriched["prompt_tokens"], 10043);
        assert_eq!(enriched["completion_tokens"], 50);
        assert_eq!(enriched["total_tokens"], 10093);
        assert_eq!(enriched["prompt_tokens_details"]["cached_tokens"], 9984);
        assert_eq!(enriched["prompt_tokens_details"]["cache_write_tokens"], 0);
        assert_eq!(enriched.get("cache_read_input_tokens"), None);
        assert_eq!(enriched.get("cache_creation_input_tokens"), None);
        assert_eq!(enriched.get("magpie_cache_unknown"), None);
    }

    #[test]
    fn does_not_accept_an_unsettled_zero_envelope() {
        assert_eq!(settled(&bill(0, 0, 0, 0)), None);
    }

    #[test]
    fn rejects_cache_that_exceeds_the_total_input() {
        let payload = bill(10043, 50, 10000, 100);
        let bill = settled(&payload).expect("settled fixture");
        assert_eq!(apply(&usage(), bill), None);
    }

    #[test]
    fn accepts_an_explicit_zero_cache_read_on_a_settled_turn() {
        let payload = bill(10043, 50, 0, 0);
        let bill = settled(&payload).expect("settled fixture");
        let enriched = apply(&usage(), bill).expect("matching turn");
        assert_eq!(enriched["prompt_tokens_details"]["cached_tokens"], 0);
        assert_eq!(enriched.get("cache_read_input_tokens"), None);
        assert_eq!(enriched.get("cache_creation_input_tokens"), None);
        assert_eq!(enriched["magpie_cache_unknown"], true);
    }
}
