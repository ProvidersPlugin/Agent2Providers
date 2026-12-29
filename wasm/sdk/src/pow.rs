//! 通用受控防机器人算力服务客户端封装（`crypto.pow.v1` / `crypto.pow.solve`）。

use crate::{host, json, Error, Result, Value};

fn parse_solutions(reply: &Value, expected_len: Option<usize>) -> Result<Vec<u64>> {
    let rows = reply["solutions"]
        .as_array()
        .filter(|rows| !rows.is_empty() && rows.len() <= 100)
        .ok_or_else(|| Error::http(503, "宿主未返回有效的算力结果列表"))?;
    if let Some(len) = expected_len {
        if rows.len() != len {
            return Err(Error::http(503, "宿主返回的算力结果数量与挑战不匹配"));
        }
    }
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let value = row
            .as_u64()
            .ok_or_else(|| Error::http(503, "宿主返回的算力结果包含无效整数"))?;
        out.push(value);
    }
    Ok(out)
}

pub fn solve_cap_sha256(
    token: &str,
    c: u64,
    s: u64,
    d: u64,
    expires: Option<i64>,
) -> Result<Vec<u64>> {
    let mut params = json!({
        "algorithm": "cap_sha256",
        "token": token,
        "c": c,
        "s": s,
        "d": d,
    });
    if let Some(exp) = expires {
        params["expires"] = json!(exp);
    }
    let reply = host("crypto.pow.solve", params)?;
    parse_solutions(&reply, Some(c as usize))
}

pub fn solve_sha256_prefix(items: &[Value], expires: Option<i64>) -> Result<Vec<u64>> {
    let mut params = json!({
        "algorithm": "sha256_prefix",
        "items": items,
    });
    if let Some(exp) = expires {
        params["expires"] = json!(exp);
    }
    let reply = host("crypto.pow.solve", params)?;
    parse_solutions(&reply, Some(items.len()))
}

pub fn solve_keccak256_match(
    prefix: &str,
    expected_hex: &str,
    max_answer: u64,
    expires: Option<i64>,
) -> Result<u64> {
    let mut params = json!({
        "algorithm": "keccak256_match",
        "prefix": prefix,
        "expected_hex": expected_hex,
        "max_answer": max_answer,
    });
    if let Some(exp) = expires {
        params["expires"] = json!(exp);
    }
    let reply = host("crypto.pow.solve", params)?;
    reply["answer"]
        .as_u64()
        .ok_or_else(|| Error::http(503, "宿主未返回有效的算力答案"))
}
