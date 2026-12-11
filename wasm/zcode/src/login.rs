//! CLI 轮询登录状态只存于宿主分配的 flow；终态与取消都销毁 poll/OAuth 凭据。
use super::{
    account, config, login_key,
    network::{self, text, ZCODE},
};
use agent2api_wasm_sdk::{
    self as sdk, json,
    state::{self, Scope},
    Error, Result, Value,
};

const KEY: &str = "cli-login";
const TTL: i64 = 300_000;

fn normalize_locale(value: &str) -> &'static str {
    match value {
        "en" => "en",
        "ja" => "ja",
        "ko" => "ko",
        "pt-BR" => "pt-BR",
        "zh-Hant" => "zh-Hant",
        _ => "zh-CN",
    }
}

fn hint_text(locale: &str, key: &str) -> &'static str {
    let index = match locale {
        "en" => 1,
        "zh-Hant" => 2,
        "ja" => 3,
        "ko" => 4,
        "pt-BR" => 5,
        _ => 0,
    };
    let lines = match key {
        "authorize" => [
            "请在官方国内版页面登录，授权结果会自动轮询，无需粘贴回调地址。",
            "Complete sign-in on the official China-edition page. Authorization is polled automatically; no callback needs to be pasted.",
            "請在官方國內版頁面登入，授權結果會自動輪詢，無須貼上回呼地址。",
            "公式の中国版ページでログインしてください。認証結果は自動で確認され、コールバックの貼り付けは不要です。",
            "공식 중국판 페이지에서 로그인하세요. 인증 결과를 자동으로 확인하므로 콜백을 붙여 넣을 필요가 없습니다。",
            "Conclua o login na página oficial da edição China. A autorização é consultada automaticamente, sem colar o retorno.",
        ],
        "resolve_key" => [
            "网页授权已完成，正在核对机构、项目并获取编码套餐密钥，请等待。",
            "Browser authorization is complete. Checking the organization and project and resolving the coding key; please wait.",
            "網頁授權已完成，正在核對機構、專案並取得編碼套餐密鑰，請稍候。",
            "ブラウザーでの認証が完了しました。組織とプロジェクトを確認し、コーディング用キーを取得しています。",
            "웹 인증이 완료되었습니다. 조직과 프로젝트를 확인하고 코딩 키를 가져오는 중입니다.",
            "A autorização no navegador foi concluída. Verificando a organização e o projeto e obtendo a chave; aguarde.",
        ],
        "cancelled" => [
            "ZCode 登录已取消或过期，请重新发起。",
            "ZCode sign-in was cancelled or expired. Start again.",
            "ZCode 登入已取消或過期，請重新發起。",
            "ZCode のログインはキャンセルされたか期限切れです。やり直してください。",
            "ZCode 로그인이 취소되었거나 만료되었습니다. 다시 시작하세요.",
            "O login do ZCode foi cancelado ou expirou. Inicie novamente.",
        ],
        "expired" => [
            "ZCode 登录已过期，请重新发起。",
            "ZCode sign-in expired. Start again.",
            "ZCode 登入已過期，請重新發起。",
            "ZCode のログインが期限切れです。やり直してください。",
            "ZCode 로그인이 만료되었습니다. 다시 시작하세요.",
            "O login do ZCode expirou. Inicie novamente.",
        ],
        _ => ["", "", "", "", "", ""],
    };
    lines[index]
}

fn epoch_ms(value: &Value) -> Option<i64> {
    network::integer(value)
        .filter(|raw| *raw > 0)
        .map(|raw| if raw > 100_000_000_000 { raw } else { raw.saturating_mul(1000) })
}

fn compute_expires_ms(data: &Value, now: i64) -> i64 {
    let Some(expires_ms) = epoch_ms(&data["expires_at"]) else {
        return now + TTL;
    };
    if let Some(server_ms) = epoch_ms(&data["server_time"]) {
        if expires_ms > server_ms {
            let ttl_ms = (expires_ms - server_ms).clamp(60_000, TTL);
            return now.saturating_add(ttl_ms);
        }
    }
    expires_ms.min(now + TTL)
}

pub fn start(params: &Value) -> Result<Value> {
    if !matches!(
        params["method"].as_str().unwrap_or(""),
        "" | "web" | "browser"
    ) {
        return Err(Error::http(400, "ZCode 登录方式无效"));
    }
    if params["payload"]["methodIndex"].as_u64().unwrap_or(0) != 0 {
        return Err(Error::http(400, "手动凭据请通过账号表单提交"));
    }
    let flow = text(params, &["flow"]);
    if flow.is_empty() {
        return Err(Error::new("宿主未分配 ZCode 登录流程"));
    }
    let version = config::app_version()?;
    let poll_token = network::random_hex(32)?;
    let device = network::uuid()?;
    let generation = network::uuid()?;
    let now = sdk::now();
    let locale = normalize_locale(
        params["payload"]["locale"]
            .as_str()
            .or_else(|| params["options"]["locale"].as_str())
            .unwrap_or("zh-CN"),
    );
    let mut working = json!({
        "pollToken": poll_token,
        "expiresAt": now + TTL,
        "deviceMid": device,
        "locale": locale,
        "phase": "initializing",
        "pollMs": 3000,
        "nextAt": now,
        "generation": generation,
    });
    let before = state::get(Scope::Login, KEY, 1)?;
    if !state::compare_exchange(Scope::Login, KEY, 1, before.revision, working.clone(), TTL)? {
        return Err(Error::http(409, "ZCode 登录流程已变化，请重新发起"));
    }
    let result = (|| -> Result<Value> {
        let reply = network::request(
            "POST",
            &format!("{ZCODE}/api/v1/oauth/cli/init"),
            json!({ "authorization": format!("Bearer {poll_token}"), "content-type": "application/json", "X-Device-Mid": device }),
            Some(&json!({ "provider": "bigmodel" })),
        )?;
        let data = network::envelope(reply, "ZCode 登录发起")?;
        let upstream_flow = text(&data, &["flow_id"]);
        let authorize = text(&data, &["authorize_url"]);
        if upstream_flow.is_empty()
            || upstream_flow.len() > 256
            || matches!(upstream_flow.as_str(), "." | "..")
            || upstream_flow.chars().any(char::is_control)
            || authorize.is_empty()
            || authorize.len() > 8192
        {
            return Err(Error::http(502, "ZCode 未返回完整登录流程"));
        }
        let mut url =
            url::Url::parse(&authorize).map_err(|_| Error::http(502, "ZCode 授权地址无效"))?;
        if url.scheme() != "https"
            || !url.username().is_empty()
            || url.password().is_some()
            || url.fragment().is_some()
            || !["https://bigmodel.cn", "https://open.bigmodel.cn", ZCODE]
                .contains(&url.origin().ascii_serialization().as_str())
        {
            return Err(Error::coded("ZCode 授权页超出国内版已知来源", "forbidden"));
        }
        let target = format!(
            "{ZCODE}/app/oauth/login?redirect=zcode%3A%2F%2Foauth%2Fcallback&app_version={version}"
        );
        let pairs = url
            .query_pairs()
            .filter(|(key, _)| key != "redirect")
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect::<Vec<_>>();
        url.set_query(None);
        url.query_pairs_mut()
            .extend_pairs(pairs)
            .append_pair("redirect", &target);
        let expires = compute_expires_ms(&data, now);
        let interval = network::integer(&data["poll_interval_sec"])
            .unwrap_or(3)
            .clamp(1, 60)
            * 1000;
        working["upstreamFlow"] = json!(upstream_flow);
        working["expiresAt"] = json!(expires);
        working["pollMs"] = json!(interval);
        working["phase"] = json!("pending");
        Ok(json!({
            "flow": flow,
            "url": url.to_string(),
            "poll_interval_ms": interval,
            "instructions": instructions(locale),
            // 授权页内嵌微信扫码（open.weixin.qq.com）与腾讯验证码（turing.captcha.qcloud.com）等第三方域，
            // 不能限制 allowed_hosts，否则 WebView2 会拦下子框架与第三方跳转。
            "external_browser": false,
            "allowed_hosts": [],
            "login_ui": { "browserMode": "choice", "manualCallback": false, "callbackInput": "url", "cookieCapture": null, "captureCallback": false }
        }))
    })();
    let current = state::get(Scope::Login, KEY, 1)?;
    if current.value["generation"] != generation || current.value["phase"] != "initializing" {
        return Err(Error::http(409, "ZCode 登录已取消或被替换"));
    }
    match result {
        Ok(response) => {
            if !state::compare_exchange(Scope::Login, KEY, 1, current.revision, working, TTL)? {
                return Err(Error::http(409, "ZCode 登录已取消或被替换"));
            }
            Ok(response)
        }
        Err(error) => {
            let _ = state::compare_exchange(Scope::Login, KEY, 1, current.revision, Value::Null, 1000);
            Err(error)
        }
    }
}

pub fn cancel() -> Result<Value> {
    for _ in 0..3 {
        let snapshot = state::get(Scope::Login, KEY, 1)?;
        if state::compare_exchange(Scope::Login, KEY, 1, snapshot.revision, Value::Null, 1000)? {
            return Ok(Value::Null);
        }
    }
    Err(Error::new("ZCode 登录状态正在变化，请重试取消"))
}

pub fn poll(_params: &Value) -> Result<Value> {
    let mut snapshot = state::get(Scope::Login, KEY, 1)?;
    let locale = normalize_locale(snapshot.value["locale"].as_str().unwrap_or("zh-CN"));
    if !snapshot.compatible || !snapshot.value.is_object() {
        return Ok(failed(hint_text(locale, "cancelled")));
    }
    let now = sdk::now();
    if snapshot.value["expiresAt"].as_i64().unwrap_or(0) <= now {
        cancel()?;
        return Ok(failed(hint_text(locale, "expired")));
    }
    if snapshot.value["phase"] == "initializing"
        || snapshot.value["busyUntil"].as_i64().unwrap_or(0) > now
        || snapshot.value["nextAt"].as_i64().unwrap_or(0) > now
    {
        return Ok(pending(locale, &snapshot.value));
    }
    if snapshot.value["busyUntil"].as_i64().unwrap_or(0) > 0
        && snapshot.value["phase"] == "create-key"
    {
        // 前一次创建调用被取消或超时，不能在结果不明时再次 POST。
        cancel()?;
        return Ok(failed("编码密钥创建结果尚未确认，请重新登录并查询已有密钥"));
    }
    let generation = snapshot.value["generation"].clone();
    let lease = network::uuid()?;
    let mut working = snapshot.value.clone();
    working["busyUntil"] = json!(now + 120_000);
    working["lease"] = json!(lease);
    if !state::compare_exchange(
        Scope::Login,
        KEY,
        1,
        snapshot.revision,
        working.clone(),
        TTL,
    )? {
        return Ok(json!({ "state": "pending" }));
    }
    snapshot = state::get(Scope::Login, KEY, 1)?;
    if snapshot.value["generation"] != generation || snapshot.value["lease"] != lease {
        return Ok(failed("ZCode 登录已取消或被替换，未执行密钥换取"));
    }
    let result = step(&mut working);
    let current = state::get(Scope::Login, KEY, 1)?;
    if current.revision != snapshot.revision
        || current.value["generation"] != generation
        || current.value["lease"] != lease
    {
        return Ok(failed("ZCode 登录已取消或被替换，未保存凭据"));
    }
    match result {
        Ok(Some(secret)) => {
            if current.value["phase"] == "pending"
                && sdk::now() >= current.value["expiresAt"].as_i64().unwrap_or(0)
            {
                state::compare_exchange(Scope::Login, KEY, 1, current.revision, Value::Null, 1000)?;
                return Ok(failed(hint_text(locale, "expired")));
            }
            let account = match account::normalized(secret) {
                Ok(account) => account,
                Err(error) => {
                    let _ = state::compare_exchange(
                        Scope::Login,
                        KEY,
                        1,
                        current.revision,
                        Value::Null,
                        1000,
                    );
                    return Err(error);
                }
            };
            if !state::compare_exchange(Scope::Login, KEY, 1, current.revision, Value::Null, 1000)?
            {
                return Ok(failed("ZCode 登录已取消，未保存凭据"));
            }
            Ok(json!({ "state": "done", "account": account }))
        }
        Ok(None) => {
            working["busyUntil"] = json!(0);
            working["nextAt"] = json!(if working["phase"] == "pending" {
                sdk::now() + working["pollMs"].as_i64().unwrap_or(3000)
            } else {
                sdk::now()
            });
            let next = working.clone();
            if !state::compare_exchange(Scope::Login, KEY, 1, current.revision, working, TTL)? {
                return Ok(failed("ZCode 登录已取消"));
            }
            Ok(pending(locale, &next))
        }
        Err(error) => {
            state::compare_exchange(Scope::Login, KEY, 1, current.revision, Value::Null, 1000)?;
            if error.code.as_deref() == Some("forbidden") {
                return Err(error);
            }
            Ok(failed(&error.message))
        }
    }
}

fn step(state: &mut Value) -> Result<Option<Value>> {
    if state["phase"] == "pending" {
        let reply = match network::request(
            "GET",
            &format!(
                "{ZCODE}/api/v1/oauth/cli/poll/{}",
                network::query(&text(state, &["upstreamFlow"]))
            ),
            json!({ "authorization": format!("Bearer {}", text(state, &["pollToken"])), "X-Device-Mid": state["deviceMid"] }),
            None,
        ) {
            Ok(reply) => reply,
            Err(error) if error.code.as_deref() == Some("forbidden") => return Err(error),
            Err(_) => return Ok(None),
        };
        if reply.status >= 500 || matches!(reply.status, 408 | 429) {
            return Ok(None);
        }
        if reply.status >= 400 {
            return Err(Error::http(401, "ZCode 登录轮询被拒，请重新发起"));
        }
        if !reply.value.is_object() {
            return Ok(None);
        }
        let code = network::integer(&reply.value["code"]).unwrap_or(0);
        if !matches!(code, 0 | 200) || reply.value["success"] == false {
            return Err(Error::http(502, format!("ZCode 登录被拒（{code}）")));
        }
        let data = &reply.value["data"];
        let phase = data["status"].as_str().unwrap_or("");
        match phase {
            "pending" | "" => return Ok(None),
            "failed" | "denied" | "cancelled" | "canceled" | "expired" => {
                return Err(Error::http(401, "ZCode 授权被拒、取消或已失效"));
            }
            "ready" => {}
            _ => return Err(Error::http(502, "ZCode 返回未知授权终态，请重新登录")),
        }
        let oauth =
            account::strip_bearer(&text(&data["bigmodel"], &["access_token", "accessToken"]));
        if oauth.is_empty() {
            return Err(Error::http(502, "ZCode 国内版登录结果缺少访问令牌"));
        }
        state["oauth"] = json!(oauth);
        state["refreshToken"] = json!(account::strip_bearer(&text(
            &data["bigmodel"],
            &["refresh_token", "refreshToken"]
        )));
        state["jwt"] = json!(account::strip_bearer(&text(data, &["token"])));
        state["userId"] = json!(account::user(&data["user"]));
        state["name"] = data["user"]["name"].clone();
        state["email"] = data["user"]["email"].clone();
        state["phase"] = json!("organization");
        state["pollToken"] = Value::Null;
        // 授权已通过上游确认，给后续换取编码密钥阶段预留充足窗口，避免临界过期误判。
        let extended = sdk::now().saturating_add(90_000);
        if extended > state["expiresAt"].as_i64().unwrap_or(0) {
            state["expiresAt"] = json!(extended);
        }
        return Ok(None);
    }
    login_key::advance(state)
}

fn failed(message: &str) -> Value {
    json!({ "state": "failed", "message": message })
}

fn instructions(locale: &str) -> &'static str {
    hint_text(normalize_locale(locale), "authorize")
}

fn pending(locale: &str, state: &Value) -> Value {
    let key = if state["phase"] == "pending" || state["phase"] == "initializing" {
        "authorize"
    } else {
        "resolve_key"
    };
    json!({ "state": "pending", "hint": hint_text(normalize_locale(locale), key) })
}

pub fn methods(locale: &str) -> Value {
    let labels = match locale {
        "en" => [
            "Browser sign-in",
            "Sign in to the China edition. The coding API key is resolved after authorization.",
            "Enter credentials",
            "Import credentials JSON",
            "Credentials JSON",
        ],
        "ja" => [
            "ブラウザーでログイン",
            "中国版にログインすると、認証後にコーディング用の API Key を取得します。",
            "認証情報を入力",
            "認証情報 JSON を取り込む",
            "認証情報 JSON",
        ],
        "ko" => [
            "브라우저 로그인",
            "중국판에서 인증하면 코딩 API Key를 가져옵니다.",
            "인증 정보 입력",
            "인증 정보 JSON 가져오기",
            "인증 정보 JSON",
        ],
        "pt-BR" => [
            "Entrar pelo navegador",
            "Entre na edição China. A chave de programação é obtida após a autorização.",
            "Inserir credenciais",
            "Importar credenciais JSON",
            "Credenciais JSON",
        ],
        "zh-Hant" => [
            "網頁登入",
            "登入 ZCode 國內版，授權後自動取得編碼套餐密鑰。",
            "手動填寫憑證",
            "匯入憑證 JSON",
            "憑證 JSON",
        ],
        _ => [
            "网页登录",
            "登录 ZCode 国内版，授权后自动取得编码套餐密钥。",
            "手动填写凭据",
            "导入凭据 JSON",
            "凭据 JSON",
        ],
    };
    let fields = match locale {
        "en" => ["User ID", "Device UUID", "Plan channel", "Coding Plan", "Start Plan", "Coding Plan only requires an API Key (no Start Plan JWT needed); Start Plan uses a JWT.", "Select or drag ZCode credentials.json / config.json, zcode-switch account JSON, or .zsb bundle files (supports batch import)."],
        "ja" => ["ユーザー ID", "デバイス UUID", "プラン経路", "Coding Plan", "Start Plan", "Coding Plan は API Key のみで利用できます（Start Plan JWT は不要）。Start Plan は JWT を入力してください。", "ZCode の credentials.json / config.json や zcode-switch の JSON / .zsb ファイルを選択またはドロップして一括取り込みできます。"],
        "ko" => ["사용자 ID", "기기 UUID", "요금제 경로", "Coding Plan", "Start Plan", "Coding Plan은 API Key만 있으면 됩니다(Start Plan JWT 불필요). Start Plan은 JWT를 입력하세요.", "ZCode credentials.json / config.json 또는 zcode-switch JSON / .zsb 파일을 선택하거나 끌어다 놓아 일괄 가져올 수 있습니다."],
        "pt-BR" => ["ID do usuário", "UUID do dispositivo", "Canal do plano", "Coding Plan", "Start Plan", "O Coding Plan precisa apenas da API Key (sem JWT); o Start Plan usa o JWT.", "Selecione ou arraste arquivos credentials.json / config.json do ZCode ou JSON / .zsb do zcode-switch (importação em lote)."],
        "zh-Hant" => ["使用者 ID", "裝置 UUID", "套餐通道", "編碼套餐", "套餐池", "編碼套餐僅填寫 API Key 即可（無需套餐 JWT）；使用套餐池時填寫 Start Plan JWT。", "支援 ZCode 原生憑證、zcode-switch 帳號 JSON 或 .zsb 匯出包，可多選檔案批量匯入。"],
        _ => ["用户 ID", "设备 UUID", "套餐通道", "编码套餐", "套餐池", "编码套餐仅填写 API Key 即可（无需套餐 JWT）；使用套餐池时填写 Start Plan JWT。", "支持 ZCode 原生凭据、zcode-switch 账号 JSON 或 .zsb 导出包，可多选文件批量导入。"],
    };
    json!({ "methods": [
        { "methodIndex": 0, "type": "oauth", "label": labels[0], "prompts": [], "browserMode": "choice", "manualCallback": false, "instructions": labels[1] },
        { "methodIndex": 1, "type": "api", "label": labels[2], "instructions": fields[5], "prompts": [
            { "key": "accessToken", "type": "text", "label": "Access Token / API Key", "secret": true, "optional": true },
            { "key": "jwt", "type": "text", "label": "Start Plan JWT", "secret": true, "optional": true },
            { "key": "userId", "type": "text", "label": fields[0], "optional": true },
            { "key": "deviceMid", "type": "text", "label": fields[1], "optional": true },
            { "key": "zcodePlan", "type": "select", "label": fields[2], "optional": true, "default": "coding-plan",
                "options": [{ "value": "coding-plan", "label": fields[3] }, { "value": "start-plan", "label": fields[4] }] }
        ] },
        { "methodIndex": 2, "type": "api", "label": labels[3], "instructions": fields[6],
          "file": { "field": "credentialJson", "accept": ".json,.zsb,.txt", "maxBytes": 262144, "binary": false },
          "prompts": [
            { "key": "credentialJson", "type": "text", "label": labels[4], "secret": true }
        ] }
    ] })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compute_expires_ms_compensates_clock_skew_when_server_time_present() {
        let now = 1_800_000_000_000_i64;
        let data = json!({
            "expires_at": 1_700_000_300_i64,
            "server_time": 1_700_000_000_i64
        });
        assert_eq!(compute_expires_ms(&data, now), now + 300_000);
    }

    #[test]
    fn methods_declare_oauth_entry() {
        let m = methods("zh-CN");
        assert_eq!(m["methods"][0]["type"], "oauth");
    }
}
