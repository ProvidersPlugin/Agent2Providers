//! 目录按账号及组织state缓存10分钟；宿主展示目录可聚合，不把展示可见性当模型权限。
//! 不声明catalog.accounts.v1，避免它把隐式自定义映射变成目录强权限闸门。

use super::{config, endpoints, errors, fallback, images, model_shape, network, session, util};
use agent2api_wasm_sdk::{
    self as sdk, json,
    state::{self, Scope, Snapshot},
    Error, Result, Value,
};

const KEY: &str = "model-catalog";
const TTL: i64 = 600_000;

fn bare_id(model: &str) -> String {
    model
        .rsplit('/')
        .next()
        .unwrap_or(model)
        .trim()
        .to_ascii_lowercase()
}

fn strip_pro_suffix(bare: &str) -> &str {
    bare.strip_suffix("-p").unwrap_or(bare)
}

fn find_thinking_in(models: &[Value], wanted_bare: &str) -> Option<Value> {
    if wanted_bare.is_empty() {
        return None;
    }
    let wanted_base = strip_pro_suffix(wanted_bare);
    let mut loose = None;
    for entry in models {
        let Some(id) = entry["id"].as_str() else {
            continue;
        };
        let Some(thinking) = entry.get("raccoonThinking").filter(|value| value.is_object()) else {
            continue;
        };
        let entry_bare = bare_id(id);
        if entry_bare == wanted_bare {
            return Some(thinking.clone());
        }
        if loose.is_none() && strip_pro_suffix(&entry_bare) == wanted_base {
            loose = Some(thinking.clone());
        }
    }
    loose
}

pub fn cached_thinking(model: &str, include_account: bool) -> Option<Value> {
    let wanted = bare_id(model);
    if wanted.is_empty() {
        return None;
    }
    if include_account {
        if let Ok(snapshot) = load() {
            if let Some(rows) = snapshot.value["catalog"]["models"].as_array() {
                if let Some(found) = find_thinking_in(rows, &wanted) {
                    return Some(found);
                }
            }
        }
    }
    if let Ok(catalog) = sdk::catalog::cached() {
        if let Some(rows) = catalog["models"].as_array() {
            if let Some(found) = find_thinking_in(rows, &wanted) {
                return Some(found);
            }
        }
    }
    find_thinking_in(&fallback::models(), &wanted)
}

pub fn fallback() -> Value {
    json!({ "models": fallback::models(), "meta": { "remote": false, "refreshed_at": 0 } })
}
fn load() -> Result<Snapshot> {
    let snapshot = state::get(Scope::Account, KEY, 1)?;
    if !snapshot.compatible {
        return Err(Error::http(409, "小浣熊目录状态格式已变化"));
    }
    Ok(snapshot)
}
fn source(session: &session::Session) -> String {
    util::hash(
        &json!({ "user": session.credential.user, "org": session.credential.org,
        "desktop": session.source.as_ref().map(|source| source.source_id.as_str()) })
        .to_string(),
    )
}
pub fn list(params: &Value) -> Result<Value> {
    if params["account"].as_str().unwrap_or("").is_empty() {
        let catalog = sdk::catalog::cached()?;
        return Ok(
            if catalog["models"].is_array() && catalog["meta"]["remote"] == true {
                catalog
            } else {
                fallback()
            },
        );
    }
    let session = session::snapshot()?;
    let snapshot = load()?;
    if snapshot.value["source"] == source(&session)
        && snapshot.value["catalog"]["models"].is_array()
    {
        Ok(snapshot.value["catalog"].clone())
    } else {
        Ok(fallback())
    }
}
fn refresh_fallback_message(error: &Error, had_remote_cache: bool, secrets: &[&str]) -> String {
    let base = errors::clean(&error.message, secrets);
    let target = if had_remote_cache {
        "已继续使用缓存模型列表"
    } else {
        "已回退使用内置模型列表"
    };
    match error.code.as_deref() {
        Some(errors::CODE_MODEL_SERVICE_DENIED) => {
            if base.contains("模型列表") {
                base
            } else {
                format!("{base}；{target}")
            }
        }
        Some(errors::CODE_EDGE_403) => {
            if base.contains("模型列表") {
                base
            } else {
                format!("{base}；{target}")
            }
        }
        _ => base,
    }
}

pub fn refresh(params: &Value) -> Result<Value> {
    let session = match session::ensure(false) {
        Ok(session) => session,
        Err(error) => {
            return Ok(json!({ "refreshed": false, "message": error.message, "count": 0 }))
        }
    };
    let old = load()?;
    let previous = if old.value["source"] == source(&session) {
        old.value["catalog"].clone()
    } else {
        fallback()
    };
    let has_thinking = previous["models"]
        .as_array()
        .is_some_and(|rows| rows.iter().any(|model| model.get("raccoonThinking").is_some()));
    let age = sdk::now().saturating_sub(previous["meta"]["refreshed_at"].as_i64().unwrap_or(0));
    if params["force"] != true
        && previous["meta"]["remote"] == true
        && has_thinking
        && (0..TTL).contains(&age)
    {
        return Ok(
            json!({ "refreshed": false, "count": previous["models"].as_array().map(Vec::len).unwrap_or(0) }),
        );
    }
    let mut headers = config::page(false)?;
    headers["Accept"] = json!("application/json");
    let result = network::request_timeout(
        "GET",
        &format!("{}/model_catalog", endpoints::LLM),
        &session.credential.token,
        &session.credential.org,
        headers,
        None,
        10_000,
    )
    .and_then(|data| {
        let mut models = model_shape::parse(&data)?;
        if !models.iter().any(|model| model["id"] == images::MODEL) {
            models.push(images::model());
        }
        Ok(sdk::catalog::refreshed(models))
    });
    match result {
        Ok(catalog) => {
            let latest = session::snapshot()?;
            if latest.record["secret"] != session.record["secret"]
                || source(&latest) != source(&session)
            {
                return Err(Error::http(
                    409,
                    "小浣熊账号或来源在目录刷新期间已变化，未保存旧结果",
                ));
            }
            if !state::compare_exchange(
                Scope::Account,
                KEY,
                1,
                old.revision,
                json!({ "source": source(&session), "catalog": catalog }),
                0,
            )? {
                let latest = load()?;
                if latest.value["source"] == source(&session)
                    && latest.value["catalog"]["models"].is_array()
                    && latest.value["catalog"]["meta"]["remote"] == true
                {
                    let mut catalog = latest.value["catalog"].clone();
                    catalog["refreshed"] = json!(false);
                    catalog["count"] =
                        json!(catalog["models"].as_array().map(Vec::len).unwrap_or(0));
                    return Ok(catalog);
                }
                return Err(Error::http(409, "小浣熊模型目录已被其他刷新更新"));
            }
            Ok(catalog)
        }
        Err(error) => {
            let mut previous = previous;
            let had_remote_cache = previous["meta"]["remote"] == true;
            previous["refreshed"] = json!(false);
            previous["count"] = json!(previous["models"].as_array().map(Vec::len).unwrap_or(0));
            previous["message"] = json!(refresh_fallback_message(
                &error,
                had_remote_cache,
                &[&session.credential.token, &session.credential.refresh],
            ));
            Ok(previous)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refresh_fallback_messages_distinguish_200114_and_edge_403() {
        let denied = errors::upstream(
            403,
            &json!({ "error": { "code": 200114, "message": "当前请求无权访问模型服务" } }),
            &[],
        );
        let msg_builtin = refresh_fallback_message(&denied, false, &[]);
        assert!(msg_builtin.contains("200114"));
        assert!(msg_builtin.contains("模型服务"));
        assert!(msg_builtin.contains("已回退使用内置模型列表"));

        let edge = errors::edge_403_non_json(true);
        let msg_cached = refresh_fallback_message(&edge, true, &[]);
        assert!(msg_cached.contains("防火墙拦截"));
        assert!(msg_cached.contains("空响应"));
        assert!(msg_cached.contains("已继续使用缓存模型列表"));
    }
}
