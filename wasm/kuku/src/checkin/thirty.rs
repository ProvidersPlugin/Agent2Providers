//! 30天活动：配置->homepage->jsToken（接口/活动页）->signin->必要时只读复核。
//! 缺signed_today不默认true；缺连续天数/积分不填0或10，也不把累计天数自行加一。

use super::{report, token};
use crate::{credentials::Credentials, endpoints, errors, network, util};
use agent2api_wasm_sdk::{json, Error, Result, Value};

fn config(value: &Value) -> Result<Option<String>> {
    let rows = value["data"]
        .as_array()
        .ok_or_else(|| Error::http(502, "库库签到活动配置格式不明，不能当作无活动"))?;
    for row in rows {
        let Some(conf) = row.get("conf_value") else {
            continue;
        };
        if !conf.is_object() {
            return Err(Error::http(502, "库库活动配置结构发生变化，未当作无活动"));
        }
        let Some(raw_tid) = conf.get("activityTid") else {
            continue;
        };
        let tid = raw_tid
            .as_str()
            .map(str::trim)
            .map(str::to_string)
            .or_else(|| conf["activityTid"].as_u64().map(|value| value.to_string()));
        if let Some(tid) = tid.filter(|tid| util::identifier(tid, 128)) {
            return Ok(Some(tid));
        }
        return Err(Error::http(502, "库库活动编号无效，未当作无活动"));
    }
    Ok(None)
}
fn homepage(c: &Credentials, tid: &str) -> Result<Value> {
    network::get(
        &format!(
            "{}{}?tid={}",
            endpoints::BASE,
            endpoints::ACTIVITY_HOME,
            util::query(tid)
        ),
        network::activity_headers(c),
        &c.secrets(),
    )
}
fn confirmed(value: &Value, outcome: &str, message: &str) -> Value {
    let mut result = report(outcome, message);
    if let Some(days) =
        util::uint(value.get("continuous")).or_else(|| util::uint(value.get("continuous_days")))
    {
        result["streak"] = json!(days);
    }
    // signPoint仅活动配置计划值，不充当到账读数；credit保留空。
    result
}
fn is_submitted_today(value: &Value, owner: &str, today: i64) -> bool {
    value["binding"] == owner && value["day"] == today && value["submitted"] == true
}
fn should_clear_on_transport_error(error: &Error) -> bool {
    !errors::host_stop(error) && matches!(error.status, Some(400 | 401 | 403 | 429))
}
fn should_clear_on_errno(code: Option<i64>) -> bool {
    matches!(code, Some(c) if c != 0 && c != 10152)
}
fn clear_submitted(key: &str, owner: &str, today: i64) {
    let Ok(current) =
        agent2api_wasm_sdk::state::get(agent2api_wasm_sdk::state::Scope::Account, key, 1)
    else {
        return;
    };
    if !current.compatible || !is_submitted_today(&current.value, owner, today) {
        return;
    }
    let _ = agent2api_wasm_sdk::state::compare_exchange(
        agent2api_wasm_sdk::state::Scope::Account,
        key,
        1,
        current.revision,
        json!({"binding": owner, "day": today, "submitted": false}),
        0,
    );
}
pub fn claim(c: &Credentials) -> Result<Option<Value>> {
    let conf = match network::get(
        &format!("{}{}", endpoints::BASE, endpoints::ACTIVITY_CONF),
        network::activity_headers(c),
        &c.secrets(),
    ) {
        Err(error) if error.status == Some(404) => return Ok(None),
        result => result?,
    };
    if let Some(code) = util::integer(&conf["errno"]) {
        if matches!(code, 151004) {
            return Ok(None);
        }
        if code != 0 {
            return Err(errors::upstream(502, Some(code), &conf, &c.secrets()));
        }
    }
    let Some(tid) = config(&conf)? else {
        return Ok(None);
    };
    let home = homepage(c, &tid)?;
    let code = util::integer(&home["errno"]);
    if matches!(code, Some(151004 | -6)) {
        return Ok(None);
    } // 此活动面板原生明确的无活动口径；freepoint仍独立验证登录。
    errors::errno(&home, &c.secrets())?;
    crate::session::unchanged(c)?;
    let data = &home["data"];
    if data["signed_today"] == true {
        return Ok(Some(confirmed(data, "done", "库库今日已签到")));
    }
    if data["signed_today"] != false {
        return Ok(Some(report(
            "failed",
            "库库活动面板未给出今日签到状态，未重复提交",
        )));
    }
    let key = format!("kuku.thirty.{}", util::hash(&tid));
    let before =
        agent2api_wasm_sdk::state::get(agent2api_wasm_sdk::state::Scope::Account, &key, 1)?;
    if !before.compatible {
        return Err(Error::http(409, "库库签到记录格式不兼容，未覆盖旧记录"));
    }
    let today = super::day()?;
    let owner = super::binding(c);
    if is_submitted_today(&before.value, &owner, today) {
        return Ok(Some(report(
            "failed",
            "库库本日签到曾提交但结果待核实，未重复提交",
        )));
    }
    let token = token::fetch(c)?;
    crate::session::unchanged(c)?;
    if !agent2api_wasm_sdk::state::compare_exchange(
        agent2api_wasm_sdk::state::Scope::Account,
        &key,
        1,
        before.revision,
        json!({"binding":owner,"day":today,"submitted":true}),
        0,
    )? {
        return Err(Error::http(409, "库库签到记录已变化，未重复提交"));
    }
    let url = format!(
        "{}{}?tid={}&jsToken={}&aid={}",
        endpoints::BASE,
        endpoints::ACTIVITY_SIGN,
        util::query(&tid),
        util::query(&token),
        endpoints::ACTIVITY_AID
    );
    let mut secrets = c.secrets();
    secrets.push(&token);
    let signed = match network::form(&url, network::activity_headers(c), "", &secrets) {
        Ok(value) => value,
        Err(error) => {
            if should_clear_on_transport_error(&error) {
                clear_submitted(&key, &owner, today);
            }
            return Err(error);
        }
    };
    crate::session::unchanged(c)?;
    let code = util::integer(&signed["errno"]);
    if code == Some(10152) {
        return Ok(Some(confirmed(data, "done", "库库确认今日已签到")));
    }
    if matches!(code, Some(8001 | 8002)) {
        clear_submitted(&key, &owner, today);
        return Ok(Some(report(
            "captcha",
            "库库签到风控未通过，请在官方客户端确认登录和活动状态",
        )));
    }
    if should_clear_on_errno(code) {
        clear_submitted(&key, &owner, today);
    }
    errors::errno(&signed, &secrets)?;
    if signed["data"]["signed_today"] == true {
        return Ok(Some(confirmed(
            &signed["data"],
            "claimed",
            "库库确认签到完成；奖励积分未提供实际到账读数",
        )));
    }
    // 响应缺失或false只做只读回查，不再次POST。
    let checked = homepage(c, &tid)?;
    errors::errno(&checked, &c.secrets())?;
    crate::session::unchanged(c)?;
    if checked["data"]["signed_today"] == true {
        Ok(Some(confirmed(
            &checked["data"],
            "claimed",
            "库库活动面板已确认今日签到；奖励积分未提供实际到账读数",
        )))
    } else {
        Ok(Some(report(
            "failed",
            "库库未确认签到完成，本次状态待核实，未重复提交",
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn submitted_marker_blocks_only_when_submitted_is_true_for_same_owner_and_day() {
        let submitted = json!({"binding": "owner-a", "day": 20440, "submitted": true});
        assert!(is_submitted_today(&submitted, "owner-a", 20440));
        assert!(!is_submitted_today(&submitted, "owner-b", 20440));
        assert!(!is_submitted_today(&submitted, "owner-a", 20441));

        let rolled_back = json!({"binding": "owner-a", "day": 20440, "submitted": false});
        assert!(!is_submitted_today(&rolled_back, "owner-a", 20440));
        assert!(!is_submitted_today(&Value::Null, "owner-a", 20440));
    }

    #[test]
    fn clears_submitted_marker_on_explicit_rejection_errnos() {
        // 风控未通过（8001/8002）与其他明确业务错误码必须清除标记以允许后续重试
        assert!(should_clear_on_errno(Some(8001)));
        assert!(should_clear_on_errno(Some(8002)));
        assert!(should_clear_on_errno(Some(-6)));
        assert!(should_clear_on_errno(Some(1000004)));
        assert!(should_clear_on_errno(Some(11002)));

        // 成功（0）、已签到（10152）与缺失 errno（结果不明）不清除标记
        assert!(!should_clear_on_errno(Some(0)));
        assert!(!should_clear_on_errno(Some(10152)));
        assert!(!should_clear_on_errno(None));
    }

    #[test]
    fn clears_submitted_marker_only_on_explicit_client_rejection_errors() {
        for status in [400, 401, 403, 429] {
            assert!(should_clear_on_transport_error(&Error::http(status, "rejected")));
        }
        // 传输超时、5xx 与宿主中止属于结果不明，保留防重放标记
        assert!(!should_clear_on_transport_error(
            &Error::http(504, "timeout").with_code("kuku_transport")
        ));
        assert!(!should_clear_on_transport_error(
            &Error::http(502, "bad gateway").with_code("kuku_upstream")
        ));
        assert!(!should_clear_on_transport_error(
            &Error::http(403, "forbidden").with_code("forbidden")
        ));
    }
}
