//! 按账号通过官方 `agy models` 刷新模型目录，10 分钟缓存 TTL，失败保留旧快照。

use super::{account, catalog_shape, credentials, errors, refresh, settings, util};
use agent2api_wasm_sdk::{
    self as sdk, antigravity_acp, json,
    state::{Scope, Snapshot},
    AccountLock, Error, Result, Value,
};

const KEY: &str = "model-catalog";
const TTL: i64 = 600_000;
const FORMAT: u64 = 3;

fn snapshot() -> Result<Snapshot> {
    let state = sdk::state::get(Scope::Account, KEY, 1)?;
    if !state.compatible {
        return Err(Error::http(409, "Antigravity 模型缓存版本变化，请重新刷新"));
    }
    Ok(state)
}

fn cached(state: &Snapshot, secret: &Value, fresh: bool) -> Option<(Vec<Value>, i64)> {
    if state.value["binding"] != credentials::binding(secret) {
        return None;
    }
    let current_format = state.value["format"].as_u64() == Some(FORMAT);
    if fresh && !current_format {
        return None;
    }
    let at = state.value["at"].as_i64()?;
    if fresh && !(0..TTL).contains(&util::now().ok()?.saturating_sub(at)) {
        return None;
    }
    let models = state.value["models"].as_array()?.clone();
    let models = catalog_shape::collapse_cached_entries(
        models
            .into_iter()
            .filter(|m| {
                !m["id"]
                    .as_str()
                    .is_some_and(|id| catalog_shape::image(id) || catalog_shape::is_orchestrator(id))
            })
            .collect(),
    );
    Some((models, at))
}

pub fn list(params: &Value) -> Result<Value> {
    if params["account"].as_str().unwrap_or("").is_empty() {
        let mut shared = sdk::catalog::cached()?;
        if shared["meta"]["remote"] == true && shared["models"].is_array() {
            if let Some(models) = shared["models"].as_array().cloned() {
                let filtered: Vec<Value> = models
                    .into_iter()
                    .filter(|m| {
                        !m["id"].as_str().is_some_and(|id| {
                            catalog_shape::image(id) || catalog_shape::is_orchestrator(id)
                        })
                    })
                    .collect();
                shared["models"] = json!(catalog_shape::collapse_cached_entries(filtered));
            }
            return Ok(shared);
        }
        return Ok(json!({
            "models": catalog_shape::fallback(),
            "meta": { "remote": false, "refreshed_at": 0 }
        }));
    }
    let record = account::current()?;
    let secret = credentials::parse(&record["secret"])?;
    Ok(match cached(&snapshot()?, &secret, false) {
        Some((models, at)) => {
            json!({ "models": models, "meta": { "remote": true, "refreshed_at": at } })
        }
        None => {
            json!({ "models": catalog_shape::fallback(), "meta": { "remote": false, "refreshed_at": 0 } })
        }
    })
}

fn load_or_fetch(record: Value, force: bool) -> Result<(Vec<Value>, i64, bool)> {
    let secret = credentials::parse(&record["secret"])?;
    let old = snapshot()?;
    if !force {
        if let Some((models, at)) = cached(&old, &secret, true) {
            return Ok((models, at, false));
        }
    }
    let reply = antigravity_acp::models(settings::agy_path().as_deref())?;
    let record = refresh::persist_patch(record, &reply["refreshedToken"]);
    let latest_secret = credentials::parse(&record["secret"])?;
    let models = catalog_shape::parse(&json!({ "models": reply["models"] }));
    if models.len() > 4096 {
        return Err(Error::http(502, "Antigravity 目录超出条目上限，未覆盖旧清单"));
    }
    let at = util::now()?;
    let value = json!({
        "format": FORMAT,
        "binding": credentials::binding(&latest_secret),
        "at": at,
        "models": models
    });
    if value.to_string().len() > 240 * 1024 {
        return Err(Error::http(
            413,
            "Antigravity 模型清单超过当前主程序缓存容量，未覆盖旧清单",
        )
        .with_code("plugin_resource_limit"));
    }
    let _ = sdk::state::compare_exchange(Scope::Account, KEY, 1, old.revision, value, 0);
    Ok((models, at, true))
}

pub fn refresh(params: &Value) -> Result<Value> {
    if params["account"].as_str().unwrap_or("").is_empty() {
        return Ok(sdk::catalog::unchanged(catalog_shape::fallback().len()));
    }
    let _before = account::current()?;
    let _lock = AccountLock::acquire()?;
    let record = account::current()?;
    match load_or_fetch(record.clone(), params["force"] == true) {
        Ok((models, at, fetched)) => {
            let host = sdk::catalog::cached()?;
            let host_stale = host["models"]
                .as_array()
                .is_some_and(|rows| catalog_shape::needs_collapse(rows));
            Ok(json!({
                "refreshed": fetched || host_stale || host["meta"]["refreshed_at"].as_i64() != Some(at),
                "count": models.len(),
                "models": models,
                "meta": { "remote": true, "refreshed_at": at }
            }))
        }
        Err(error) if errors::local(&error) => Err(error),
        Err(error) => {
            let secret = credentials::parse(&record["secret"])?;
            let count = cached(&snapshot()?, &secret, false)
                .map(|(m, _)| m.len())
                .unwrap_or_else(|| catalog_shape::fallback().len());
            Ok(json!({ "refreshed": false, "count": count, "message": error.message }))
        }
    }
}

pub fn for_account(record: &Value) -> Result<Vec<Value>> {
    let secret = credentials::parse(&record["secret"])?;
    Ok(cached(&snapshot()?, &secret, false)
        .map(|(models, _)| models)
        .unwrap_or_else(catalog_shape::fallback))
}
