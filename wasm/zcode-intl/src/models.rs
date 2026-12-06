//! 官方客户端发布目录经固定 CDN 读取；国际套餐池追加当前账号真实账单模型。
//! 静态清单仅用于尚未取得远程目录的兜底，配置只提供模型事实，不授予访问资格。
use super::{account, config, network, usage_billing, usage_sources};
use agent2api_wasm_sdk::{
    self as sdk, http, json,
    state::{self, Scope},
    AccountLock, Error, Result, Value,
};
use regex::{Regex, RegexBuilder};

const CDN: &str = "https://cdn-zcode.z.ai";
const TTL: i64 = 600_000;
const CACHE_KEY: &str = "international-models";
const MODELS: [(&str, &str, i64); 12] = [
    ("glm-5.4", "GLM-5.4", 128_000),
    ("glm-5.3", "GLM-5.3", 128_000),
    ("glm-5.3-flash", "GLM-5.3 Flash", 128_000),
    ("glm-5.2", "GLM-5.2", 128_000),
    ("glm-5.1", "GLM-5.1", 64_000),
    ("glm-5", "GLM-5", 64_000),
    ("glm-5-turbo", "GLM-5 Turbo", 64_000),
    ("glm-4.7", "GLM-4.7", 131_072),
    ("glm-4.6", "GLM-4.6", 131_072),
    ("glm-4.5-air", "GLM-4.5 Air", 98_304),
    ("glm-4.6v", "GLM-4.6V", 32_768),
    ("glm-5v-turbo", "GLM-5V Turbo", 131_072),
];

pub fn list() -> Vec<Value> {
    MODELS
        .iter()
        .map(|(id, name, _)| {
            let mut model = json!({ "id": id, "name": name, "supportsToolCall": true });
            if matches!(*id, "glm-4.6v" | "glm-5v-turbo") {
                model["supportsReasoning"] = json!(false);
            }
            match *id {
                "glm-5.4" => {
                    model["supportsImages"] = json!(true);
                    model["supportsVideo"] = json!(true);
                    model["maxInputTokens"] = json!(500_000);
                    model["maxOutputTokens"] = json!(128_000);
                    model["supportsReasoning"] = json!(true);
                    model["reasoningLevels"] = json!(["low", "high", "max"]);
                    model["reasoningDefaultLevel"] = json!("max");
                }
                "glm-5.3" | "glm-5.3-flash" => {
                    model["supportsVideo"] = json!(*id == "glm-5.3-flash");
                    model["reasoningLevels"] = json!(["low", "high", "max"]);
                    model["reasoningDefaultLevel"] = json!("max");
                }
                "glm-5.2" => {
                    model["reasoningLevels"] = json!(["minimal", "high", "max"]);
                    model["reasoningDefaultLevel"] = json!("max");
                }
                _ => {}
            }
            model
        })
        .collect()
}

pub fn max_output(model: &str) -> Option<i64> {
    MODELS
        .iter()
        .find(|(id, _, _)| id.eq_ignore_ascii_case(model.trim()))
        .map(|(_, _, max)| *max)
}

fn binding(record: &Value) -> String {
    config::model_verification_binding(record)
}

fn valid_cache(value: &Value, record: &Value, version: &str) -> bool {
    value["models"].is_array()
        && value["meta"]["remote"] == true
        && value["meta"]["source"] == CDN
        && value["meta"]["binding"] == binding(record)
        && value["meta"]["version"] == version
}

fn fallback_snapshot(start_plan: bool) -> Value {
    let models = list()
        .into_iter()
        .filter(|model| {
            !start_plan
                || matches!(
                    model["id"].as_str(),
                    Some("glm-5.4" | "glm-5.3-flash" | "glm-5.2" | "glm-5-turbo")
                )
        })
        .collect::<Vec<_>>();
    json!({ "models": models, "meta": { "remote": false, "refreshed_at": 0 } })
}

pub fn current(params: &Value) -> Result<Value> {
    if params["account"].as_str().is_none_or(str::is_empty) {
        return Ok(fallback_snapshot(false));
    }
    let record = account::record()?;
    let cached = state::get(Scope::Account, CACHE_KEY, 1)?;
    let version = config::app_version()?;
    account::unchanged(&record)?;
    if cached.compatible && valid_cache(&cached.value, &record, &version) {
        return Ok(cached.value);
    }
    Ok(fallback_snapshot(
        account::plan(&record["secret"]) == account::START,
    ))
}

fn released(version: &str) -> Result<Value> {
    let response = network::request(
        "GET",
        &format!(
            "{}/api/v1/client/configs?app_version={}&platform={}",
            network::ZCODE,
            network::query(version),
            config::PLATFORM
        ),
        config::identity_headers(version, None),
        None,
    )?;
    let data = network::envelope(response, "ZCode 国际版模型配置查询")?;
    let raw = data["configs"]["builtin_provider_config_json"]
        .as_str()
        .ok_or_else(|| Error::http(502, "ZCode 国际版未返回官方模型配置地址"))?;
    let url =
        url::Url::parse(raw).map_err(|_| Error::http(502, "ZCode 国际版模型配置地址无效"))?;
    if url.scheme() != "https"
        || !url.username().is_empty()
        || url.password().is_some()
        || url.origin().ascii_serialization() != CDN
        || url.fragment().is_some()
    {
        return Err(Error::coded(
            "ZCode 国际版模型配置超出固定官方 CDN",
            "forbidden",
        ));
    }
    let response = http::open_timeout(
        "GET",
        url.as_str(),
        json!({ "Accept": "application/json" }),
        None,
        15_000,
    )?;
    if !(200..300).contains(&response.status) {
        return Err(Error::http(502, "ZCode 国际版官方模型配置下载失败"));
    }
    serde_json::from_slice(&response.bytes(4 * 1024 * 1024)?)
        .map_err(|_| Error::http(502, "ZCode 国际版官方模型配置不是有效 JSON"))
}

pub fn refresh(params: &Value) -> Result<Value> {
    let force = params["force"] == true;
    let record = account::record()?;
    let version = config::app_version()?;
    let cached = state::get(Scope::Account, CACHE_KEY, 1)?;
    if !force
        && cached.compatible
        && valid_cache(&cached.value, &record, &version)
        && cached.value["meta"]["refreshed_at"]
            .as_i64()
            .is_some_and(|at| at > 0 && at <= sdk::now() && sdk::now() - at < TTL)
    {
        account::unchanged(&record)?;
        return Ok(sdk::catalog::unchanged(
            cached.value["models"].as_array().map_or(0, Vec::len),
        ));
    }
    let document = released(&version)?;
    let is_start = account::plan(&record["secret"]) == account::START;
    let provider = if is_start {
        "account:zai-start-plan"
    } else {
        "account:zai-individual-coding-plan"
    };
    let (mut models, compiled) = parse(&document, provider)?;
    if is_start {
        merge_billing_models(&record, &version, &compiled, &mut models)?;
    }
    if json!(models).to_string().len() > 240 * 1024 {
        return Err(Error::http(502, "ZCode 国际版模型清单超过存储限制"));
    }
    account::unchanged(&record)?;
    if config::app_version()? != version {
        return Err(Error::http(409, "ZCode 国际版配置已变化，请重新刷新目录"));
    }
    let mut result = sdk::catalog::refreshed(models);
    let now = sdk::now();
    result["meta"]["refreshed_at"] = json!(now);
    result["meta"]["binding"] = json!(binding(&record));
    result["meta"]["version"] = json!(version);
    result["meta"]["source"] = json!(CDN);
    result["meta"]["providerRule"] = json!(provider);
    let _lock = AccountLock::acquire()?;
    account::unchanged(&record)?;
    let before = state::get(Scope::Account, CACHE_KEY, 1)?;
    if !state::compare_exchange(
        Scope::Account,
        CACHE_KEY,
        1,
        before.revision,
        result.clone(),
        0,
    )? {
        return Err(Error::http(409, "国际模型目录正在更新，请重试"));
    }
    drop(_lock);
    Ok(result)
}

fn merge_billing_models(
    record: &Value,
    version: &str,
    compiled: &[(Regex, Value)],
    models: &mut Vec<Value>,
) -> Result<()> {
    let data = usage_billing::read_version(record, version)?;
    let sources = usage_sources::billing(&data);
    let mut names = Vec::new();
    let now = sdk::now();
    for source in sources.iter().filter(|source| {
        source["endsAt"]
            .as_i64()
            .is_none_or(|at| at <= 0 || at > now)
    }) {
        for value in source["models"].as_array().into_iter().flatten() {
            add(&mut names, value)?;
        }
    }
    if names.is_empty()
        && (!data["plans"].as_array().is_none_or(Vec::is_empty)
            || !data["balances"].as_array().is_none_or(Vec::is_empty))
        && sources.iter().any(|source| {
            source["models"].as_array().is_none_or(Vec::is_empty)
                && source["endsAt"]
                    .as_i64()
                    .is_none_or(|at| at <= 0 || at > now)
        })
    {
        return Err(Error::http(
            502,
            "ZCode 国际版当前套餐未返回模型范围，未用空清单覆盖旧目录",
        ));
    }
    if !names.is_empty() {
        for name in &names {
            if !models.iter().any(|model| {
                model["id"]
                    .as_str()
                    .is_some_and(|id| id.eq_ignore_ascii_case(name))
            }) {
                let (extra, _) = build_model(name, compiled, &[])?;
                models.push(extra);
            }
        }
        models.retain(|model| {
            model["id"]
                .as_str()
                .is_some_and(|id| names.iter().any(|name| name.eq_ignore_ascii_case(id)))
        });
    }
    Ok(())
}

pub fn selected(model: &str) -> Option<Value> {
    let record = account::record().ok()?;
    let version = config::app_version().ok()?;
    let local = state::get(Scope::Account, CACHE_KEY, 1).ok()?;
    if local.compatible && valid_cache(&local.value, &record, &version) {
        if let Some(model) = local.value["models"].as_array()?.iter().find(|value| {
            value["id"]
                .as_str()
                .is_some_and(|id| id.eq_ignore_ascii_case(model.trim()))
        }) {
            return Some(model.clone());
        }
    }
    let cached = sdk::catalog::cached().ok()?;
    if valid_cache(&cached, &record, &version) {
        cached["models"]
            .as_array()?
            .iter()
            .find(|value| {
                value["id"]
                    .as_str()
                    .is_some_and(|id| id.eq_ignore_ascii_case(model.trim()))
            })
            .cloned()
    } else {
        None
    }
}

fn rules<'a>(value: &'a Value, key: &str) -> Result<&'a [Value]> {
    let Some(value) = value.get(key) else {
        return Ok(&[]);
    };
    value
        .as_array()
        .filter(|items| items.len() <= 4096)
        .map(Vec::as_slice)
        .ok_or_else(|| Error::http(502, "ZCode 官方模型规则不是有限数组"))
}

fn id(value: &Value) -> Result<&str> {
    value
        .as_str()
        .map(str::trim)
        .filter(|id| !id.is_empty() && id.len() <= 512 && !id.chars().any(char::is_control))
        .ok_or_else(|| Error::http(502, "ZCode 官方模型标识格式无效"))
}

fn add(ids: &mut Vec<String>, value: &Value) -> Result<()> {
    let id = id(value)?;
    if !ids.iter().any(|existing| existing.eq_ignore_ascii_case(id)) {
        ids.push(id.to_string());
    }
    if ids.len() > 256 {
        return Err(Error::http(502, "ZCode 国际版模型清单超过数量限制"));
    }
    Ok(())
}

fn build_model(
    model_id: &str,
    compiled: &[(Regex, Value)],
    specific: &[&Value],
) -> Result<(Value, bool)> {
    let base = list().into_iter().find(|model| {
        model["id"]
            .as_str()
            .is_some_and(|id| id.eq_ignore_ascii_case(model_id))
    });
    let display = base
        .as_ref()
        .and_then(|model| model["name"].as_str())
        .filter(|_| model_id.chars().all(|ch| !ch.is_ascii_uppercase()))
        .unwrap_or(model_id)
        .to_string();
    let mut model = base.unwrap_or_else(|| json!({ "supportsToolCall": true }));
    model["id"] = json!(model_id.to_ascii_lowercase());
    model["name"] = json!(display);
    let mut enabled = true;
    for (pattern, options) in compiled {
        if pattern.is_match(model_id) {
            apply(&mut model, &mut enabled, options)?;
        }
    }
    for rule in specific.iter().filter(|rule| {
        rule["modelId"]
            .as_str()
            .is_some_and(|id| id.eq_ignore_ascii_case(model_id))
    }) {
        apply(&mut model, &mut enabled, &rule["config"])?;
    }
    Ok((model, enabled))
}

fn parse(value: &Value, provider: &str) -> Result<(Vec<Value>, Vec<(Regex, Value)>)> {
    let config = value.get("config").unwrap_or(value);
    let provider_rules = rules(&config["providerConfigRules"], "providerRules")?;
    let model_config = &config["modelConfigRules"];
    let specific = rules(model_config, "builtinProviderModelRules")?;
    let global = rules(model_config, "modelRules")?;
    if global.len() > 256 {
        return Err(Error::http(502, "ZCode 官方模型属性规则过多"));
    }
    let mut ids = Vec::new();
    let mut recognized = false;
    for rule in provider_rules
        .iter()
        .filter(|rule| rule["providerId"] == provider)
    {
        recognized = true;
        let values = rule
            .get("builtinModelIds")
            .or_else(|| rule["config"].get("builtinModelIds"))
            .ok_or_else(|| Error::http(502, "国际版模型规则缺少本通道清单"))?;
        let values = values
            .as_array()
            .filter(|values| values.len() <= 256)
            .ok_or_else(|| Error::http(502, "国际版模型规则清单格式无效"))?;
        for value in values {
            add(&mut ids, value)?;
        }
    }
    let specific = specific
        .iter()
        .filter(|rule| rule["providerId"] == provider)
        .collect::<Vec<_>>();
    for rule in &specific {
        recognized = true;
        add(&mut ids, &rule["modelId"])?;
    }
    if !recognized {
        return Err(Error::http(502, "官方配置未包含国际版本通道，保留原目录"));
    }
    let mut compiled = Vec::new();
    let mut pattern_bytes = 0usize;
    for rule in global {
        let pattern = rule["modelMatch"]
            .as_str()
            .filter(|text| !text.is_empty() && text.len() <= 2048)
            .ok_or_else(|| Error::http(502, "ZCode 官方模型匹配规则无效"))?;
        pattern_bytes = pattern_bytes.saturating_add(pattern.len());
        if pattern_bytes > 64 * 1024 {
            return Err(Error::http(502, "ZCode 官方模型匹配规则超过总量限制"));
        }
        let regex = RegexBuilder::new(&format!("^(?:{pattern})$"))
            .case_insensitive(true)
            .size_limit(256 * 1024)
            .dfa_size_limit(256 * 1024)
            .build()
            .map_err(|_| Error::http(502, "ZCode 官方模型匹配规则不可解析"))?;
        compiled.push((regex, rule["config"].clone()));
    }
    let mut models = Vec::new();
    for model_id in ids {
        let (model, enabled) = build_model(&model_id, &compiled, &specific)?;
        if enabled {
            models.push(model);
        }
    }
    Ok((models, compiled))
}

fn apply(model: &mut Value, enabled: &mut bool, options: &Value) -> Result<()> {
    if let Some(value) = options["enabled"].as_bool() {
        *enabled = value;
    }
    let properties = &options["properties"];
    for (output, input) in [
        ("supportsToolCall", &properties["supportsToolCall"]),
        (
            "supportsImages",
            &properties["inputFormat"]["supportsImage"],
        ),
        ("supportsVideo", &properties["inputFormat"]["supportsVideo"]),
    ] {
        if let Some(value) = input.as_bool() {
            model[output] = json!(value);
        }
    }
    for (output, input) in [
        ("maxInputTokens", &properties["contextWindow"]),
        (
            "maxOutputTokens",
            &options["optionSpecs"]["maxOutputTokens"]["max"],
        ),
    ] {
        if let Some(value) = input
            .as_u64()
            .filter(|value| *value > 0 && *value <= 16_000_000)
        {
            model[output] = json!(value);
        }
    }
    if let Some(levels) = options["optionSpecs"]["reasoningLevel"].get("values") {
        let levels = levels
            .as_array()
            .filter(|levels| levels.len() <= 32)
            .ok_or_else(|| Error::http(502, "ZCode 官方思考档位格式无效"))?;
        let mut names = Vec::new();
        for level in levels {
            let level = level
                .as_str()
                .filter(|value| {
                    !value.is_empty() && value.len() <= 64 && !value.chars().any(char::is_control)
                })
                .ok_or_else(|| Error::http(502, "ZCode 官方思考档位无效"))?;
            let name = match level {
                "disabled" => "none",
                "enabled" => "high",
                _ => level,
            };
            if ["none", "minimal", "low", "medium", "high", "xhigh", "max"].contains(&name)
                && !names.contains(&name)
            {
                names.push(name);
            }
        }
        if !names.is_empty() {
            model["supportsReasoning"] = json!(names.iter().any(|name| *name != "none"));
            model["reasoningLevels"] = json!(names);
        }
    }
    Ok(())
}
