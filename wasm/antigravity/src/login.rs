//! 官方 `agy acp --login` 交互式登录流程：
//! 授权地址、PKCE 校验、换取令牌与全部权限范围均由官方 `agy` 完成，主程序安全转存凭据。

use super::{account, i18n, settings, util};
use agent2api_wasm_sdk::{
    self as sdk, antigravity_acp, json,
    state::{Scope, Snapshot},
    Error, Result, Value,
};

const KEY: &str = "oauth";
const TTL: i64 = 600_000;

fn flow(params: &Value) -> Result<&str> {
    params["flow"]
        .as_str()
        .filter(|f| {
            f.strip_prefix("login_")
                .is_some_and(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
        })
        .ok_or_else(|| Error::http(503, "Antigravity 需要主程序分配受控登录流程"))
}

fn load() -> Result<Snapshot> {
    let state = sdk::state::get(Scope::Login, KEY, 1)?;
    if !state.compatible {
        return Err(Error::http(409, "Antigravity 登录状态已变化，请重新发起"));
    }
    Ok(state)
}

fn active(state: &Snapshot) -> Result<()> {
    if !matches!(state.value["phase"].as_str(), Some("pending" | "exchange"))
        || state.value["deadline"]
            .as_i64()
            .is_none_or(|at| util::now().map_or(true, |now| now >= at))
    {
        return Err(Error::http(409, "Antigravity 登录已取消、完成或过期"));
    }
    Ok(())
}

fn save(previous: &Snapshot, value: Value) -> Result<()> {
    if previous.value["deadline"]
        .as_i64()
        .is_some_and(|at| util::now().map_or(true, |now| now >= at))
    {
        return Err(Error::http(409, "Antigravity 登录已过期，未写入迟到结果"));
    }
    if !sdk::state::compare_exchange(Scope::Login, KEY, 1, previous.revision, value, TTL)? {
        return Err(Error::http(409, "Antigravity 登录步骤已变化，未重复换证"));
    }
    Ok(())
}

pub fn start(params: &Value) -> Result<Value> {
    let flow = flow(params)?;
    if params["payload"]["methodIndex"]
        .as_u64()
        .is_some_and(|index| index != 0)
        || params["method"].as_str().is_some_and(|m| m != "browser")
    {
        return Err(Error::http(
            400,
            "Antigravity 请使用官方登录；手工凭据导入请从添加账号提交",
        ));
    }
    let previous = load()?;
    if !previous.value.is_null() {
        return Err(Error::http(409, "Antigravity 登录流程已存在"));
    }
    let started = antigravity_acp::login_start(flow, settings::agy_path().as_deref())?;
    let url = started["url"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| Error::http(502, "官方 agy 未返回有效的 Google 登录地址"))?;
    let payload = params["payload"]
        .get("inputs")
        .filter(|value| value.is_object())
        .unwrap_or(&params["payload"]);
    let name = util::safe_text(&util::text(payload, &["name"]), 100);
    let locale = params["payload"]["locale"].as_str().unwrap_or("zh-CN");
    let deadline = util::now()?.saturating_add(TTL);
    save(
        &previous,
        json!({ "phase": "pending", "deadline": deadline, "name": name }),
    )?;
    Ok(json!({
        "flow": flow,
        "url": url,
        "poll_interval_ms": 0,
        "instructions": i18n::instructions(locale),
        "external_browser": true,
        "allowed_hosts": [],
        "login_ui": {
            "browserMode": "external",
            "manualCallback": true,
            "callbackInput": "code",
            "captureCallback": false,
            "cookieCapture": null,
            "loopbackTargets": []
        }
    }))
}

pub fn callback(params: &Value) -> Result<Value> {
    let flow = flow(params)?;
    let previous = load()?;
    active(&previous)?;
    if previous.value["phase"] != "pending" {
        return Err(Error::http(409, "Antigravity 授权已在处理，不能重复提交"));
    }
    let input = params["url"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| params["code"].as_str())
        .unwrap_or("");
    let reply = match antigravity_acp::login_callback(flow, input) {
        Ok(val) => val,
        Err(error) => {
            let _ = save(&previous, json!({ "phase": "done" }));
            return Ok(json!({
                "state": "failed",
                "message": error.message,
                "code": error.code
            }));
        }
    };
    if reply["retryable"] == true {
        return Ok(json!({
            "state": "pending",
            "retryable": true,
            "hint": reply["hint"].as_str().unwrap_or("请粘贴页面显示的授权码或完整回调地址")
        }));
    }
    let token = reply["token"].clone();
    let name = previous.value["name"].as_str().map(str::to_string);
    save(&previous, json!({ "phase": "done" }))?;
    match account::normalized(token, "agy-login", name.as_deref()) {
        Ok(account) => Ok(sdk::login::done(account)),
        Err(error) => Ok(json!({
            "state": "failed",
            "message": error.message,
            "code": error.code
        })),
    }
}

pub fn poll(params: &Value) -> Result<Value> {
    flow(params)?;
    let state = load()?;
    Ok(if active(&state).is_ok() {
        json!({ "state": "pending", "hint": "请在浏览器完成 Google 登录后复制并粘贴页面显示的授权码" })
    } else {
        json!({ "state": "failed", "message": "Antigravity 登录流程已结束或过期" })
    })
}

pub fn cancel(params: &Value) -> Result<Value> {
    let flow = flow(params)?;
    let _ = antigravity_acp::login_cancel(flow);
    for _ in 0..3 {
        let state = load()?;
        if sdk::state::compare_exchange(
            Scope::Login,
            KEY,
            1,
            state.revision,
            json!({ "phase": "cancelled" }),
            TTL,
        )? {
            return Ok(Value::Null);
        }
    }
    Err(Error::http(409, "Antigravity 登录状态仍在变化，请稍后取消"))
}
