//! 国内登录由官方auth/state与auth/token轮询收尾，不增加callback要求。
//! 宿主flow隔离Scope::Login；官方state和取得的token只放私有登录状态，CAS阻止取消后复活。
use super::{account, endpoints, headers, network, util};
use agent2api_wasm_sdk::{
    self as sdk, json,
    state::{self, Scope, Snapshot},
    Error, Result, Value,
};

const KEY: &str = "browser-login";
const TTL: i64 = 600_000;
fn flow(params: &Value) -> Result<&str> {
    params["flow"]
        .as_str()
        .filter(|s| !s.is_empty() && s.len() <= 256 && !s.chars().any(char::is_control))
        .ok_or_else(|| Error::http(400, "主程序未提供可信WorkBuddy登录流程"))
}
fn load() -> Result<Snapshot> {
    let state = state::get(Scope::Login, KEY, 1)?;
    if !state.compatible {
        return Err(Error::http(409, "登录状态格式已变化，请重新发起"));
    }
    Ok(state)
}
fn save(snapshot: &Snapshot, value: Value) -> Result<bool> {
    let ttl = value["until"]
        .as_i64()
        .map(|at| at.saturating_sub(sdk::now()).clamp(1000, TTL))
        .unwrap_or(1000);
    state::compare_exchange(Scope::Login, KEY, 1, snapshot.revision, value, ttl)
}
pub fn methods(locale: &str) -> Value {
    let labels = match locale {
        "en" => [
            "CLI Browser Sign-in (Recommended)",
            "Desktop Browser Sign-in",
            "Import credentials JSON",
            "Credentials JSON",
        ],
        "zh-Hant" => [
            "CLI 網頁登入（推薦）",
            "桌面端網頁登入",
            "匯入登入態 JSON",
            "登入態 JSON",
        ],
        "ja" => [
            "CLI ブラウザーログイン（推奨）",
            "デスクトップ版ブラウザーログイン",
            "認証 JSON を取り込む",
            "認証 JSON",
        ],
        "ko" => [
            "CLI 브라우저 로그인 (권장)",
            "데스크톱 브라우저 로그인",
            "인증 JSON 가져오기",
            "인증 JSON",
        ],
        "pt-BR" => [
            "Login pelo navegador CLI (Recomendado)",
            "Login pelo navegador Desktop",
            "Importar JSON de login",
            "JSON de credenciais",
        ],
        _ => [
            "CLI 网页登录（推荐）",
            "桌面端网页登录",
            "导入登录态 JSON",
            "登录态 JSON",
        ],
    };
    let (cli_hint, desktop_hint, file_hint) = match locale {
        "en" => (
            "Sign in via the official CLI channel to avoid desktop 401 session revocations. Re-signing in with an existing account switches it in place.",
            "Sign in via the legacy desktop channel on the official page; continues automatically without pasting a callback.",
            "Select or paste a WorkBuddy credential file to import the account; encrypted WorkBuddy 5.6+ files require browser sign-in.",
        ),
        "zh-Hant" => (
            "使用官方 CLI 通道登入，可避免桌面端裝置校驗造成的 401 掉線；既有帳號用此方式重登即可原地切換通道。",
            "沿用桌面端通道在官方頁面完成登入，完成後會自動繼續，不需貼上回呼。",
            "選擇或貼上 WorkBuddy 憑據檔案即可匯入帳號；5.6 及以後的加密登入檔案請改用網頁登入。",
        ),
        "ja" => (
            "公式 CLI チャネルでログインし、デスクトップ版の 401 セッション失効を回避します。既存アカウントで再ログインするとそのまま切り替わります。",
            "従来のデスクトップチャネルで公式ページからログインします。コールバックの貼り付けは不要です。",
            "WorkBuddy の認証ファイルを選択または貼り付けてアカウントを取り込めます。5.6 以降の暗号化ファイルはブラウザーでログインしてください。",
        ),
        "ko" => (
            "공식 CLI 채널로 로그인해 데스크톱 401 세션 만료를 방지합니다. 기존 계정으로 다시 로그인하면 그대로 전환됩니다.",
            "기존 데스크톱 채널로 공식 페이지에서 로그인합니다. 콜백 주소를 붙여 넣을 필요가 없습니다.",
            "WorkBuddy 인증 파일을 선택하거나 붙여넣어 계정을 가져올 수 있습니다. 5.6 이후 암호화된 파일은 브라우저 로그인을 사용하세요.",
        ),
        "pt-BR" => (
            "Entre pelo canal oficial CLI para evitar revogações 401 do cliente desktop. Entrar novamente com uma conta existente faz a troca no local.",
            "Entre pelo canal desktop tradicional na página oficial; continua automaticamente sem colar retorno.",
            "Selecione ou cole um arquivo de credenciais do WorkBuddy para importar a conta; arquivos criptografados do WorkBuddy 5.6+ exigem login pelo navegador.",
        ),
        _ => (
            "使用官方 CLI 通道登录，避免桌面端设备校验导致的 401 掉登录；已有账号用此方式重登可原地切换通道。",
            "沿用桌面端通道在官方页面完成登录，完成后会自动继续，不需要粘贴回调。",
            "选择或粘贴 WorkBuddy 凭据文件即可导入账号；5.6 及以后的加密登录文件请改用网页登录。",
        ),
    };
    let desktop = sdk::login::desktop_method(2, "WorkBuddy", locale);
    json!({ "methods": [
        { "methodIndex": 3, "type": "oauth", "label": labels[0], "prompts": [], "browserMode": "choice", "manualCallback": false, "instructions": cli_hint },
        { "methodIndex": 0, "type": "oauth", "label": labels[1], "prompts": [], "browserMode": "choice", "manualCallback": false, "instructions": desktop_hint },
        { "methodIndex": 1, "type": "api", "label": labels[2], "instructions": file_hint, "prompts": [{ "key": "credentialJson", "label": labels[3], "type": "text", "secret": true }] },
        desktop
    ] })
}
fn ensure_cli_auth_url_version(raw: &str) -> String {
    let Ok(mut parsed) = url::Url::parse(raw) else {
        return raw.to_string();
    };
    let has_version = parsed
        .query_pairs()
        .any(|(key, value)| key == "version" && !value.is_empty());
    if has_version {
        return raw.to_string();
    }
    parsed
        .query_pairs_mut()
        .append_pair("version", endpoints::CLI_VERSION);
    parsed.into()
}
fn allowed(url: &str) -> bool {
    url::Url::parse(url).ok().is_some_and(|url| {
        url.scheme() == "https"
            && url.username().is_empty()
            && url.password().is_none()
            && url.port_or_known_default() == Some(443)
            && url.host_str().is_some_and(|host| {
                [
                    "workbuddy.cn",
                    "codebuddy.cn",
                    "tencent.com",
                    "qq.com",
                    "wechat.com",
                    "tenpay.com",
                ]
                .iter()
                .any(|known| host == *known || host.ends_with(&format!(".{known}")))
            })
    })
}
pub fn start(params: &Value) -> Result<Value> {
    let flow = flow(params)?;
    if params["method"]
        .as_str()
        .is_some_and(|s| !matches!(s, "" | "browser" | "web"))
    {
        return Err(Error::http(400, "请选择WorkBuddy网页登录入口"));
    }
    let method_index = match params["payload"].get("methodIndex") {
        None | Some(Value::Null) => 3,
        Some(value) => value
            .as_u64()
            .ok_or_else(|| Error::http(400, "请选择WorkBuddy网页登录入口"))?,
    };
    let is_cli = match method_index {
        3 => true,
        0 => false,
        _ => return Err(Error::http(400, "请选择WorkBuddy网页登录入口")),
    };
    let previous = load()?;
    if previous.value.is_object() {
        return Err(Error::http(409, "WorkBuddy登录已发起，请使用当前页面"));
    }
    let until = sdk::now().saturating_add(TTL);
    if !save(&previous, json!({ "phase": "starting", "until": until }))? {
        return Err(Error::http(409, "登录流程已变化"));
    }
    let reserved = load()?;
    if reserved.value["phase"] != "starting" || reserved.value["until"] != until {
        return Err(Error::http(409, "WorkBuddy登录已取消或更新"));
    }
    let device_id = util::uuid()?;
    let machine_id = util::random_hex(32)?;
    let (origin, state_path, state_headers) = if is_cli {
        (
            endpoints::CLI_ORIGIN,
            "/v2/plugin/auth/state?platform=CLI",
            headers::login_cli(true, Some(&device_id), Some(&machine_id))?,
        )
    } else {
        (
            endpoints::ORIGIN,
            "/v2/plugin/auth/state?platform=workbuddy",
            headers::login(true, Some(&device_id), Some(&machine_id))?,
        )
    };
    let data = network::request(
        "POST",
        origin,
        state_path,
        state_headers,
        Some(&json!({})),
        &[],
    )?;
    let state = util::text(&data, &["state", "authState"]);
    let raw_url = util::text(&data, &["authUrl"]);
    let url = if is_cli {
        ensure_cli_auth_url_version(&raw_url)
    } else {
        raw_url
    };
    if state.is_empty()
        || state.len() > 4096
        || state.chars().any(char::is_control)
        || !allowed(&url)
    {
        return Err(Error::http(502, "WorkBuddy未返回有效的官方授权地址"));
    }
    let channel = if is_cli {
        account::CHANNEL_CLI
    } else {
        account::CHANNEL_DESKTOP
    };
    if !save(
        &reserved,
        json!({ "phase": "waiting", "channel": channel, "state": state, "deviceId": device_id, "machineId": machine_id, "until": until, "nextPoll": sdk::now() }),
    )? {
        return Err(Error::http(409, "登录已取消或更新"));
    }
    Ok(
        json!({ "flow": flow, "url": url, "poll_interval_ms": 3000, "external_browser": false,
        "instructions": "在官方页面完成登录，主程序会自动继续；不需要回填回调。",
        "allowed_hosts": ["workbuddy.cn", "codebuddy.cn", "tencent.com", "qq.com", "wechat.com", "tenpay.com"],
        "login_ui": { "browserMode": "choice", "manualCallback": false, "callbackInput": "url", "cookieCapture": null, "captureCallback": false } }),
    )
}
fn visible(value: &Value) -> Value {
    match value["phase"].as_str() {
        Some("done") => sdk::login::done(value["account"].clone()),
        Some("cancelled") => json!({ "state": "failed", "message": "登录已取消" }),
        Some("failed") => json!({ "state": "failed", "message": value["message"] }),
        _ => json!({ "state": "pending", "hint": "等待官方登录或账号资料就绪" }),
    }
}
pub fn poll(params: &Value) -> Result<Value> {
    flow(params)?;
    let previous = load()?;
    if matches!(
        previous.value["phase"].as_str(),
        Some("done" | "failed" | "cancelled")
    ) {
        return Ok(visible(&previous.value));
    }
    if previous.value["until"].as_i64().unwrap_or(0) <= sdk::now() {
        return Ok(json!({ "state": "failed", "message": "登录已过期，请重新发起" }));
    }
    if !matches!(
        previous.value["phase"].as_str(),
        Some("waiting" | "profile")
    ) {
        return Ok(visible(&previous.value));
    }
    if previous.value["nextPoll"].as_i64().unwrap_or(0) > sdk::now() {
        return Ok(visible(&previous.value));
    }
    let mut reserved = previous.value.clone();
    reserved["nextPoll"] = json!(sdk::now() + 3000);
    let reservation = util::random_hex(16)?;
    reserved["pollReservation"] = json!(reservation);
    if !save(&previous, reserved)? {
        return Ok(visible(&load()?.value));
    }
    let previous = load()?;
    if previous.value["pollReservation"] != reservation
        || !matches!(
            previous.value["phase"].as_str(),
            Some("waiting" | "profile")
        )
    {
        return Ok(visible(&previous.value));
    }
    let mut next = previous.value.clone();
    let is_cli = next["channel"] == account::CHANNEL_CLI;
    let origin = if is_cli {
        endpoints::CLI_ORIGIN
    } else {
        endpoints::ORIGIN
    };
    if !next["auth"].is_object() {
        let state = util::text(&next, &["state"]);
        let poll_headers = if is_cli {
            headers::login_cli(false, None, None)?
        } else {
            headers::login(false, None, None)?
        };
        let reply = match network::raw(
            "GET",
            origin,
            &format!("/v2/plugin/auth/token?state={}", endpoints::encode(&state)),
            poll_headers,
            None,
        ) {
            Ok(reply) => reply,
            Err(_) => {
                return Ok(
                    json!({ "state": "pending", "hint": "官方登录查询暂未完成，将继续等待" }),
                )
            }
        };
        if reply.code() == Some(11217) {
            return Ok(visible(&next));
        }
        let retryable = matches!(reply.status, 408 | 429) || reply.status >= 500;
        let data = match reply.checked(&[&state]) {
            Ok(data) => data,
            Err(_) if retryable => return Ok(visible(&next)),
            Err(error) => {
                let failed =
                    json!({ "phase": "failed", "until": next["until"], "message": error.message });
                if !save(&previous, failed.clone())? {
                    return Ok(visible(&load()?.value));
                }
                return Ok(visible(&failed));
            }
        };
        if util::text(&data, &["accessToken"]).is_empty() {
            return Ok(visible(&next));
        }
        let mut auth = data;
        for (absolute, relative) in [
            ("expiresAt", "expiresIn"),
            ("refreshExpiresAt", "refreshExpiresIn"),
        ] {
            if let Some(at) = util::expires(&auth, absolute, relative, sdk::now()) {
                auth[absolute] = json!(at);
            }
        }
        next["phase"] = json!("profile");
        next["auth"] = auth;
        if !save(&previous, next.clone())? {
            return Ok(visible(&load()?.value));
        }
    }
    let previous = load()?;
    if previous.value["phase"] != "profile" || previous.value["pollReservation"] != reservation {
        return Ok(visible(&previous.value));
    }
    let is_cli = previous.value["channel"] == account::CHANNEL_CLI;
    let origin = if is_cli {
        endpoints::CLI_ORIGIN
    } else {
        endpoints::ORIGIN
    };
    let auth = &previous.value["auth"];
    let saved_device_id = util::text(&previous.value, &["deviceId"]);
    let saved_machine_id = util::text(&previous.value, &["machineId"]);
    let mut profile_auth = auth.clone();
    if is_cli {
        profile_auth["channel"] = json!(account::CHANNEL_CLI);
        profile_auth["platform"] = json!("CLI");
    }
    if !saved_device_id.is_empty() {
        profile_auth["deviceId"] = json!(saved_device_id);
    }
    if !saved_machine_id.is_empty() {
        profile_auth["machineId"] = json!(saved_machine_id);
    }
    let token = util::text(auth, &["accessToken"]);
    let expected = util::claims(&token)
        .map(|claims| util::text(&claims, &["sub", "userId", "uid"]))
        .unwrap_or_default();
    let state_param = util::text(&previous.value, &["state"]);
    let primary_path = if is_cli && !state_param.is_empty() {
        format!(
            "/v2/plugin/login/account?state={}",
            endpoints::encode(&state_param)
        )
    } else {
        "/v2/plugin/account".to_string()
    };
    let profile = network::raw_timeout(
        "GET",
        origin,
        &primary_path,
        headers::login_account(&profile_auth)?,
        None,
        4000,
    );
    let attempts = previous.value["profileAttempts"].as_u64().unwrap_or(0);
    let mut profile = match profile {
        Ok(reply) if reply.code() == Some(12151) && attempts < 5 => {
            let mut next = previous.value.clone();
            next["profileAttempts"] = json!(attempts + 1);
            save(&previous, next.clone())?;
            return Ok(visible(&next));
        }
        Ok(reply) => reply.checked(&[&token]).unwrap_or(Value::Null),
        Err(_) => Value::Null,
    };
    if is_cli && util::text(&profile, &["uid"]).is_empty() {
        profile = network::raw_timeout(
            "GET",
            origin,
            "/v2/plugin/account",
            headers::login_account(&profile_auth)?,
            None,
            4000,
        )
        .and_then(|reply| reply.checked(&[&token]))
        .unwrap_or(Value::Null);
    }
    let mut list = Value::Null;
    if util::text(&profile, &["uid"]).is_empty() {
        list = network::raw_timeout(
            "GET",
            origin,
            "/v2/plugin/accounts",
            headers::login_account(&profile_auth)?,
            None,
            4000,
        )
        .and_then(|reply| reply.checked(&[&token]))
        .unwrap_or(Value::Null);
        let rows: Vec<_> = list["accounts"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|row| expected.is_empty() || row["uid"] == expected)
            .collect();
        let last: Vec<_> = rows
            .iter()
            .copied()
            .filter(|row| match &row["lastLogin"] {
                Value::Bool(value) => *value,
                Value::String(value) => !value.trim().is_empty(),
                Value::Number(value) => value.as_f64().is_some_and(|value| value > 0.0),
                _ => false,
            })
            .collect();
        profile = if last.len() == 1 {
            last[0].clone()
        } else if rows.len() == 1 {
            rows[0].clone()
        } else {
            Value::Null
        };
    }
    if util::text(&profile, &["uid"]).is_empty() && !expected.is_empty() {
        let claims = util::claims(&token).unwrap_or(Value::Null);
        profile = json!({ "uid": expected, "nickname": util::text(&claims, &["nickname", "name", "preferred_username", "email"]) });
    }
    let profile_type = util::text(&profile, &["type"]);
    let enterprise = util::text(&profile, &["enterpriseId"]);
    if !enterprise.is_empty() && util::text(&profile, &["enterpriseName"]).is_empty()
        || enterprise.is_empty()
            && !profile_type.is_empty()
            && !profile_type.eq_ignore_ascii_case("personal")
    {
        if list.is_null() {
            list = network::raw_timeout(
                "GET",
                origin,
                "/v2/plugin/accounts",
                headers::login_account(&profile_auth)?,
                None,
                4000,
            )
            .and_then(|reply| reply.checked(&[&token]))
            .unwrap_or(Value::Null);
        }
        let uid = util::text(&profile, &["uid"]);
        let rows: Vec<_> = list["accounts"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|row| {
                util::text(row, &["uid"]) == uid
                    && !util::text(row, &["enterpriseId"]).is_empty()
                    && (enterprise.is_empty() || util::text(row, &["enterpriseId"]) == enterprise)
            })
            .collect();
        let typed: Vec<_> = rows
            .iter()
            .copied()
            .filter(|row| util::text(row, &["type"]).eq_ignore_ascii_case(&profile_type))
            .collect();
        let selected = if rows.len() == 1 {
            Some(rows[0])
        } else if enterprise.is_empty() && typed.len() == 1 {
            Some(typed[0])
        } else {
            None
        };
        if let Some(selected) = selected {
            for key in [
                "enterpriseId",
                "enterpriseName",
                "departmentFullName",
                "oneidAccountId",
                "idp",
                "type",
            ] {
                let value = util::text(selected, &[key]);
                if util::text(&profile, &[key]).is_empty() && !value.is_empty() {
                    profile[key] = json!(value);
                }
            }
        }
        if enterprise.is_empty() && util::text(&profile, &["enterpriseId"]).is_empty() {
            let failed = json!({ "phase": "failed", "until": previous.value["until"], "message": "官方已选择企业账号，但所属企业无法唯一确认；请重新登录或导入完整登录态" });
            if !save(&previous, failed.clone())? {
                return Ok(visible(&load()?.value));
            }
            return Ok(visible(&failed));
        }
    }
    let uid = util::text(&profile, &["uid"]);
    let result = if uid.is_empty() || !expected.is_empty() && uid != expected {
        json!({ "phase": "failed", "until": previous.value["until"], "message": "官方登录成功但账号身份无法确认，请重新发起" })
    } else {
        let mut parse_payload = json!({ "account": profile, "auth": auth });
        if is_cli {
            parse_payload["channel"] = json!(account::CHANNEL_CLI);
            parse_payload["platform"] = json!("CLI");
            parse_payload["endpoint"] = json!(endpoints::CLI_ORIGIN);
        }
        if !saved_device_id.is_empty() {
            parse_payload["deviceId"] = json!(saved_device_id);
        }
        if !saved_machine_id.is_empty() {
            parse_payload["machineId"] = json!(saved_machine_id);
        }
        match account::parse(&parse_payload, None).and_then(account::bundle) {
            Ok(account) => {
                json!({ "phase": "done", "until": previous.value["until"], "account": account })
            }
            Err(error) => {
                json!({ "phase": "failed", "until": previous.value["until"], "message": error.message })
            }
        }
    };
    if !save(&previous, result.clone())? {
        return Ok(visible(&load()?.value));
    }
    Ok(visible(&result))
}
pub fn cancel(params: &Value) -> Result<Value> {
    flow(params)?;
    for _ in 0..3 {
        let previous = load()?;
        if save(
            &previous,
            json!({ "phase": "cancelled", "until": sdk::now().saturating_add(TTL) }),
        )? {
            return Ok(Value::Null);
        }
    }
    Err(Error::http(409, "登录状态正在变化，请重试取消"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_login_method_is_default_first_and_keeps_legacy_indices() {
        let declared = methods("zh-CN");
        let rows = declared["methods"].as_array().unwrap();
        assert_eq!(rows.len(), 4);
        assert_eq!(rows[0]["methodIndex"], 3);
        assert_eq!(rows[0]["type"], "oauth");
        assert_eq!(rows[1]["methodIndex"], 0);
        assert_eq!(rows[1]["type"], "oauth");
        assert_eq!(rows[2]["methodIndex"], 1);
        assert_eq!(rows[2]["type"], "api");
        assert_eq!(rows[3]["methodIndex"], 2);
        assert_eq!(rows[3]["type"], "desktop");
    }

    #[test]
    fn cli_auth_url_appends_version_only_when_absent() {
        let added = ensure_cli_auth_url_version("https://www.codebuddy.cn/login?state=abc");
        assert!(added.contains("state=abc"));
        assert!(added.contains(&format!("version={}", endpoints::CLI_VERSION)));

        let kept = ensure_cli_auth_url_version(
            "https://www.codebuddy.cn/login?state=abc&version=9.9.9",
        );
        assert_eq!(
            kept,
            "https://www.codebuddy.cn/login?state=abc&version=9.9.9"
        );
    }
}
