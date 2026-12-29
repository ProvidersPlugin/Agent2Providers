//! 国内版 OAuth 登录态 → 默认项目名为 zcode-api-key 的推理密钥。
//! 优先按 ZCode 4.0 协议调用 access_tokens 换取短期项目访问令牌（PAT）并保存位置信息供自动续换；
//! 若端点不可用或未开启，再尝试 legacy copy secret 或单段编码密钥兼容链路。
//! 每次轮询只做一个阶段；已发送的创建请求结果不明时停止，不重复创建密钥。
use super::{
    account, config,
    network::{self, text, BIZ},
};
use agent2api_wasm_sdk::{self as sdk, json, Error, Result, Value};

const NAME: &str = "zcode-api-key";
const CODING_PLAN_SCENE: i64 = 1;

pub struct PatLocation {
    pub org_id: String,
    pub project_id: String,
    pub api_key_id: String,
    pub expires_at_ms: i64,
}

pub struct ResolvedCodingKey {
    pub access_token: String,
    pub pat: Option<PatLocation>,
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 256
        && !matches!(id, "." | "..")
        && !id.chars().any(char::is_control)
}

fn valid_token(token: &str) -> bool {
    !token.is_empty() && token.len() <= 32 * 1024 && !token.contains(['\r', '\n', '\0'])
}

fn contains_sensitive_segment(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    [
        "/api/biz/",
        "/v1/organization/",
        "/organization/",
        "/projects/",
        "/api_keys",
        "/access_tokens",
        "org-",
        "org_",
        "proj-",
        "proj_",
    ]
    .iter()
    .any(|pattern| lower.contains(pattern))
}

fn sanitized_message(value: &Value) -> Option<String> {
    let raw = [
        value.get("msg"),
        value.get("message"),
        value.pointer("/error/msg"),
        value.pointer("/error/message"),
    ]
    .into_iter()
    .flatten()
    .find_map(Value::as_str)
    .map(str::trim)
    .filter(|text| !text.is_empty())?;
    let cleaned = raw.chars().filter(|ch| !ch.is_control()).collect::<String>();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        return None;
    }
    let redacted = if contains_sensitive_segment(trimmed) {
        let mut kept = Vec::new();
        for token in trimmed.split_whitespace() {
            if contains_sensitive_segment(token) {
                if let Some(pos) = token.find('/') {
                    let prefix = token[..pos].trim_end_matches(|ch| matches!(ch, '：' | ':'));
                    if !prefix.is_empty()
                        && !prefix.eq_ignore_ascii_case("http")
                        && !prefix.eq_ignore_ascii_case("https")
                        && !contains_sensitive_segment(prefix)
                    {
                        kept.push(prefix.to_string());
                    }
                }
                continue;
            }
            kept.push(token.to_string());
        }
        let joined = kept.join(" ");
        if joined.trim().is_empty() {
            "上游接口不可用或路径受限".to_string()
        } else {
            joined
        }
    } else {
        trimmed.to_string()
    };
    let clipped = redacted.chars().take(160).collect::<String>();
    let clipped = clipped.trim();
    (!clipped.is_empty()).then(|| clipped.to_string())
}

fn is_copy_refused(error: &Error) -> bool {
    error.code.as_deref() != Some("forbidden")
        && (error.status == Some(403) || error.upstream_code == Some(403))
}

fn is_endpoint_unavailable(error: &Error) -> bool {
    if error.code.as_deref() == Some("forbidden") {
        return false;
    }
    if matches!(error.status, Some(404 | 405 | 501))
        || matches!(error.upstream_code, Some(404 | 405 | 501))
    {
        return true;
    }
    let lower = error.message.to_ascii_lowercase();
    [
        "接口不存在",
        "路由不存在",
        "方法不支持",
        "not found",
        "no route",
        "route not found",
        "does not exist",
        "unknown api",
        "unknown endpoint",
        "not implemented",
        "method not allowed",
    ]
    .iter()
    .any(|pattern| lower.contains(pattern))
}

fn request(
    stage: &str,
    method: &str,
    path: &str,
    authorization: &str,
    body: Option<&Value>,
) -> Result<Value> {
    let reply = network::request(
        method,
        &format!("{BIZ}{path}"),
        json!({ "Authorization": authorization, "Content-Type": "application/json" }),
        body,
    )
    .map_err(|mut error| {
        if error.code.as_deref() != Some("forbidden") {
            error.message = format!(
                "ZCode 编码密钥接口连接失败或响应中断（{stage}），请重新登录核对"
            );
        }
        error
    })?;
    let upstream_code = reply
        .value
        .get("code")
        .or_else(|| reply.value.get("status"))
        .and_then(network::integer);
    let detail = sanitized_message(&reply.value);
    if !(200..300).contains(&reply.status) {
        let mut error = Error::http(
            if matches!(reply.status, 401 | 403 | 404 | 405 | 501) {
                reply.status
            } else {
                502
            },
            match detail {
                Some(msg) => format!(
                    "ZCode 编码密钥换取失败（{stage}，HTTP {}：{msg}）",
                    reply.status
                ),
                None => format!("ZCode 编码密钥换取失败（{stage}，HTTP {}）", reply.status),
            },
        );
        error.upstream_code = upstream_code;
        return Err(error);
    }
    if !reply.value.is_object() && !reply.value.is_array() {
        return Err(Error::http(
            502,
            format!("ZCode 编码密钥接口返回无效数据（{stage}）"),
        ));
    }
    let code_field = reply
        .value
        .get("code")
        .or_else(|| reply.value.get("status"));
    let code_failed = code_field.is_some_and(|code| {
        !(network::integer(code).is_some_and(|code| matches!(code, 0 | 200))
            || code.as_str() == Some(""))
    });
    if code_failed || reply.value["success"] == false {
        let status = match upstream_code {
            Some(401) => 401,
            Some(403) => 403,
            Some(404) => 404,
            Some(405) => 405,
            Some(501) => 501,
            _ => 502,
        };
        let mut error = Error::http(
            status,
            match detail {
                Some(msg) => format!("ZCode 编码密钥换取被拒（{stage}：{msg}）"),
                None => format!("ZCode 编码密钥换取被拒（{stage}）"),
            },
        );
        error.upstream_code = upstream_code;
        return Err(error);
    }
    Ok(reply.value.get("data").cloned().unwrap_or(reply.value))
}

fn keys_path_parts(org_id: &str, project_id: &str) -> String {
    format!(
        "/api/biz/v1/organization/{}/projects/{}/api_keys",
        network::query(org_id),
        network::query(project_id)
    )
}

fn keys_path(state: &Value) -> String {
    keys_path_parts(&text(state, &["orgId"]), &text(state, &["projectId"]))
}

fn is_team_project(project: &Value) -> bool {
    network::integer(&project["projectType"]) == Some(2)
}

fn pick_default_org_project(data: &Value) -> Result<(String, String)> {
    let orgs = data["organizations"]
        .as_array()
        .or_else(|| data["orgs"].as_array())
        .ok_or_else(|| Error::http(502, "ZCode 账号没有可用机构"))?;
    let mut chosen: Option<(&Value, &Value)> = None;
    for prefer_non_team in [true, false] {
        for org in orgs {
            let Some(projects) = org["projects"].as_array() else {
                continue;
            };
            let candidates: Vec<&Value> = projects
                .iter()
                .filter(|item| !prefer_non_team || !is_team_project(item))
                .collect();
            if candidates.is_empty() {
                continue;
            }
            let project = candidates
                .iter()
                .copied()
                .find(|item| text(item, &["projectName", "name"]).contains("默认项目"))
                .or_else(|| candidates.first().copied());
            let Some(project) = project else {
                continue;
            };
            let is_default_org = text(org, &["organizationName", "name"]).contains("默认机构");
            if chosen.is_none() || is_default_org {
                chosen = Some((org, project));
                if is_default_org {
                    break;
                }
            }
        }
        if chosen.is_some() {
            break;
        }
    }
    let (org, project) = chosen.ok_or_else(|| Error::http(502, "ZCode 默认机构没有可用项目"))?;
    let org_id = text(org, &["organizationId", "id", "orgId"]);
    let project_id = text(project, &["projectId", "id"]);
    if !valid_id(&org_id) || !valid_id(&project_id) {
        return Err(Error::http(502, "ZCode 默认机构或项目标识缺失或无效"));
    }
    Ok((org_id, project_id))
}

fn parse_pat_expiry_ms(data: &Value, asked_ms: i64) -> Option<i64> {
    let mut best: Option<i64> = None;
    for key in ["expiresAt", "expires_at"] {
        if let Some(raw) = network::integer(&data[key]).filter(|value| *value > 0) {
            let ms = if raw > 100_000_000_000 {
                raw
            } else {
                raw.saturating_mul(1000)
            };
            best = Some(best.map_or(ms, |cur| cur.min(ms)));
        }
    }
    for key in ["expiresIn", "expires_in"] {
        if let Some(raw) = network::integer(&data[key]).filter(|value| *value > 0) {
            let ms = asked_ms.saturating_add(raw.saturating_mul(1000));
            best = Some(best.map_or(ms, |cur| cur.min(ms)));
        }
    }
    best
}

/// 按 ZCode 4.0 协议用项目密钥 ID 和业务令牌换取短期项目访问令牌（PAT）。
/// 注意：access_tokens 接口在国内外均使用 Bearer 前缀鉴权。
pub fn mint_project_token(
    org_id: &str,
    project_id: &str,
    api_key_id: &str,
    oauth_token: &str,
) -> Result<(String, i64)> {
    if !valid_id(org_id) || !valid_id(project_id) || !valid_id(api_key_id) {
        return Err(Error::http(502, "ZCode 项目密钥位置信息无效"));
    }
    let bare = account::strip_bearer(oauth_token);
    if !valid_token(&bare) {
        return Err(Error::http(401, "ZCode 缺少有效的业务登录令牌"));
    }
    let version = config::app_version()?;
    let asked = sdk::now();
    let path = format!(
        "{}/{}/access_tokens",
        keys_path_parts(org_id, project_id),
        network::query(api_key_id)
    );
    let data = request(
        "换取项目访问令牌",
        "POST",
        &path,
        &format!("Bearer {bare}"),
        Some(&json!({ "clientType": "zcode", "clientVersion": version })),
    )
    .map_err(|error| {
        if error.code.as_deref() != Some("forbidden")
            && (matches!(error.status, Some(401 | 403))
                || matches!(error.upstream_code, Some(401 | 403)))
        {
            Error::http(
                401,
                "ZCode 登录态已失效，无法换取项目访问令牌，请重新登录",
            )
            .with_code("refresh_token_expired")
        } else {
            error
        }
    })?;
    if data["enable"] == false {
        return Err(Error::http(
            403,
            "ZCode 该项目的访问令牌开关已关闭，请在智谱开放平台控制台核对套餐后重试",
        )
        .with_code("zcode_pat_disabled"));
    }
    let token = text(&data, &["accessToken", "access_token"]);
    if !valid_token(&token) {
        return Err(Error::http(502, "ZCode 未返回有效的项目访问令牌"));
    }
    let expires_at_ms = parse_pat_expiry_ms(&data, asked)
        .filter(|exp| *exp > sdk::now())
        .ok_or_else(|| Error::http(502, "ZCode 未返回有效的项目访问令牌有效期"))?;
    Ok((token, expires_at_ms))
}

fn exchange_secret_or_pat(
    org_id: &str,
    project_id: &str,
    api_key_id: &str,
    oauth: &str,
) -> Result<(String, Option<PatLocation>)> {
    if !valid_id(api_key_id) {
        return Err(Error::http(502, "ZCode 编码密钥标识无效"));
    }
    // ZCode 4.0 起优先使用短期项目访问令牌（/access_tokens），避免先请求已停用的 copy 接口。
    match mint_project_token(org_id, project_id, api_key_id, oauth) {
        Ok((token, expires_at_ms)) => Ok((
            token,
            Some(PatLocation {
                org_id: org_id.to_string(),
                project_id: project_id.to_string(),
                api_key_id: api_key_id.to_string(),
                expires_at_ms,
            }),
        )),
        Err(pat_err)
            if is_endpoint_unavailable(&pat_err)
                || pat_err.code.as_deref() == Some("zcode_pat_disabled") =>
        {
            let copy_path = format!(
                "{}/copy/{}",
                keys_path_parts(org_id, project_id),
                network::query(api_key_id)
            );
            match request("读取密钥明文", "GET", &copy_path, oauth, None) {
                Ok(data) => {
                    let secret = text(&data, &["secretKey", "secret_key"]);
                    if !secret.is_empty() {
                        return Ok((format!("{api_key_id}.{secret}"), None));
                    }
                    if pat_err.code.as_deref() == Some("zcode_pat_disabled") {
                        return Err(pat_err);
                    }
                    Ok((api_key_id.to_string(), None))
                }
                Err(copy_err) if copy_err.code.as_deref() == Some("forbidden") => Err(copy_err),
                Err(_) if pat_err.code.as_deref() == Some("zcode_pat_disabled") => Err(pat_err),
                Err(copy_err)
                    if is_copy_refused(&copy_err) || is_endpoint_unavailable(&copy_err) =>
                {
                    Ok((api_key_id.to_string(), None))
                }
                Err(copy_err) => Err(copy_err),
            }
        }
        Err(pat_err) => Err(pat_err),
    }
}

pub fn advance(state: &mut Value) -> Result<Option<Value>> {
    let oauth = text(state, &["oauth"]);
    if oauth.is_empty() {
        return Err(Error::http(401, "ZCode 登录流程缺少授权凭据"));
    }
    match state["phase"].as_str().unwrap_or("") {
        "organization" => {
            let data = request(
                "查询默认机构与项目",
                "GET",
                "/api/biz/customer/getCustomerInfo",
                &oauth,
                None,
            )?;
            let (org_id, project_id) = pick_default_org_project(&data)?;
            state["orgId"] = json!(org_id);
            state["projectId"] = json!(project_id);
            state["phase"] = json!("list-key");
        }
        "list-key" => {
            let result = request("查询密钥列表", "GET", &keys_path(state), &oauth, None);
            let data = match result {
                Ok(data) => data,
                Err(error) if error.code.as_deref() == Some("forbidden") => return Err(error),
                // 仅明确没有列表权限或旧接口不存在时沿用创建兼容；超时/未知结果不能冒充空清单。
                Err(error)
                    if error
                        .status
                        .is_some_and(|status| matches!(status, 403 | 404)) =>
                {
                    Value::Null
                }
                Err(error) => return Err(error),
            };
            if !data.is_array()
                && !data["list"].is_array()
                && !data["apiKeys"].is_array()
                && !data.is_null()
            {
                return Err(Error::http(502, "ZCode 编码密钥列表格式无效，未创建新密钥"));
            }
            let existing = data
                .as_array()
                .or_else(|| data["list"].as_array())
                .or_else(|| data["apiKeys"].as_array())
                .into_iter()
                .flatten()
                .find(|item| item["name"] == NAME && !text(item, &["apiKey"]).is_empty())
                .map(|item| text(item, &["apiKey"]));
            if let Some(key) = existing {
                state["apiKey"] = json!(key);
                state["phase"] = json!("copy-secret");
            } else {
                state["phase"] = json!("create-key");
            }
        }
        "create-key" => {
            let data = request(
                "创建编码密钥",
                "POST",
                &keys_path(state),
                &oauth,
                Some(&json!({ "name": NAME, "usageScene": CODING_PLAN_SCENE })),
            )?;
            let key = text(&data, &["apiKey"]);
            if key.is_empty() {
                return Err(Error::http(502, "ZCode 未返回新建的编码套餐密钥"));
            }
            state["apiKey"] = json!(key);
            state["phase"] = json!("copy-secret");
        }
        "copy-secret" => {
            let org_id = text(state, &["orgId"]);
            let project_id = text(state, &["projectId"]);
            let key = text(state, &["apiKey"]);
            if key.is_empty() {
                return Err(Error::http(502, "ZCode 登录流程缺少编码密钥"));
            }
            let (access, pat) = exchange_secret_or_pat(&org_id, &project_id, &key, &oauth)?;
            let mut account = json!({
                "accessToken": access,
                "oauthAccessToken": oauth,
                "jwt": state["jwt"],
                "deviceMid": state["deviceMid"],
                "userId": state["userId"],
                "name": state["name"],
                "email": state["email"],
                "idPrefix": "zcode-user-",
                "zcodePlan": account::CODING
            });
            if let Some(pat) = pat {
                account["codingKeyMode"] = json!(account::PAT_MODE);
                account["codingKeyOrgId"] = json!(pat.org_id);
                account["codingKeyProjectId"] = json!(pat.project_id);
                account["codingKeyId"] = json!(pat.api_key_id);
                account["codingPatExpiresAt"] = json!(pat.expires_at_ms);
            }
            let refresh = text(state, &["refreshToken"]);
            if !refresh.is_empty() {
                account["oauthRefreshToken"] = json!(refresh);
            }
            return Ok(Some(account));
        }
        _ => return Err(Error::new("ZCode 登录流程阶段无效")),
    }
    Ok(None)
}

/// 用国内版 OAuth 访问令牌换取默认项目的编码套餐凭据（`zcode-api-key` 或 PAT）。
/// `allow_create` 为 false 时仅查询已有密钥，不新建，适合导入时顺带补齐编码凭据。
pub fn resolve_coding_key(
    oauth: &str,
    location_hint: Option<&(String, String, String)>,
    allow_create: bool,
) -> Result<ResolvedCodingKey> {
    let oauth = account::strip_bearer(oauth);
    if oauth.is_empty() {
        return Err(Error::http(401, "ZCode 缺少 OAuth 访问令牌"));
    }
    if let Some((org_id, project_id, key_id)) = location_hint {
        if valid_id(org_id) && valid_id(project_id) && valid_id(key_id) {
            if let Ok((access_token, pat)) =
                exchange_secret_or_pat(org_id, project_id, key_id, &oauth)
            {
                return Ok(ResolvedCodingKey { access_token, pat });
            }
        }
    }
    let data = request(
        "查询默认机构与项目",
        "GET",
        "/api/biz/customer/getCustomerInfo",
        &oauth,
        None,
    )?;
    let (org_id, project_id) = pick_default_org_project(&data)?;
    let path = keys_path_parts(&org_id, &project_id);
    let list = match request("查询密钥列表", "GET", &path, &oauth, None) {
        Ok(data) => data,
        Err(error) if error.code.as_deref() == Some("forbidden") => return Err(error),
        Err(error) if error.status.is_some_and(|status| matches!(status, 403 | 404)) => Value::Null,
        Err(error) => return Err(error),
    };
    let existing = list
        .as_array()
        .or_else(|| list["list"].as_array())
        .or_else(|| list["apiKeys"].as_array())
        .into_iter()
        .flatten()
        .find(|item| item["name"] == NAME && !text(item, &["apiKey"]).is_empty())
        .map(|item| text(item, &["apiKey"]));
    let key = match existing {
        Some(key) => key,
        None if allow_create => {
            let created = request(
                "创建编码密钥",
                "POST",
                &path,
                &oauth,
                Some(&json!({ "name": NAME, "usageScene": CODING_PLAN_SCENE })),
            )?;
            let key = text(&created, &["apiKey"]);
            if key.is_empty() {
                return Err(Error::http(502, "ZCode 未返回新建的编码套餐密钥"));
            }
            key
        }
        None => {
            return Ok(ResolvedCodingKey {
                access_token: String::new(),
                pat: None,
            })
        }
    };
    let (access_token, pat) = exchange_secret_or_pat(&org_id, &project_id, &key, &oauth)?;
    Ok(ResolvedCodingKey { access_token, pat })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copy_refused_matches_upstream_403_but_not_host_forbidden() {
        let http_403 = Error::http(403, "ZCode 编码密钥换取失败（读取密钥明文，HTTP 403）");
        assert!(is_copy_refused(&http_403));

        let mut biz_403 = Error::http(502, "rejected");
        biz_403.upstream_code = Some(403);
        assert!(is_copy_refused(&biz_403));

        let host_forbidden = Error::coded("origin denied", "forbidden");
        assert!(!is_copy_refused(&host_forbidden));
    }

    #[test]
    fn pick_default_org_project_prefers_personal_default() {
        let data = json!({
            "organizations": [
                {
                    "organizationId": "team-org",
                    "organizationName": "Team",
                    "projects": [{ "projectId": "team-p", "projectName": "Team", "projectType": 2 }]
                },
                {
                    "organizationId": "own-org",
                    "organizationName": "默认机构",
                    "projects": [
                        { "projectId": "own-p", "projectName": "默认项目", "projectType": 1 }
                    ]
                }
            ]
        });
        let (org_id, project_id) = pick_default_org_project(&data).expect("should select personal default");
        assert_eq!(org_id, "own-org");
        assert_eq!(project_id, "own-p");
    }

    #[test]
    fn redacts_org_project_key_paths_and_detects_missing_endpoint() {
        let payload = json!({
            "code": 1000,
            "success": false,
            "msg": "接口不存在：/v1/organization/org-secret123/projects/proj_secret456/api_keys/copy/key_secret789"
        });
        let detail = sanitized_message(&payload).expect("should keep semantic prefix");
        assert_eq!(detail, "接口不存在");
        assert!(!detail.contains("org-secret123"));
        assert!(!detail.contains("proj_secret456"));
        assert!(!detail.contains("key_secret789"));

        let err = Error::http(502, format!("ZCode 编码密钥换取被拒（读取密钥明文：{detail}）"));
        assert!(is_endpoint_unavailable(&err));

        let host_err = Error::coded("接口不存在：forbidden", "forbidden");
        assert!(!is_endpoint_unavailable(&host_err));
    }
}
