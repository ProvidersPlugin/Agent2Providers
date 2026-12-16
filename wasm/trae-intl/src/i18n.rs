//! TRAE 国际版 5 语登录方式与引导文案。

use agent2api_wasm_sdk::{json, Value};

pub const WEB: &str = "在浏览器打开 TRAE 国际版（trae.ai）完成授权后将自动回传登录结果；远程访问面板且未自动返回时，按提示粘贴回调地址即可。";

fn texts(locale: &str) -> [&'static str; 9] {
    match locale {
        "en" => [
            "Browser PKCE sign-in",
            "Open the official TRAE Global (trae.ai) page in your browser to authorize and complete sign-in automatically; when accessing remotely, paste the callback URL if it does not return automatically.",
            "Paste credentials",
            "Import credentials JSON",
            "Enter an Access Token to add the account; include Refresh Token and device keys to enable automatic renewal.",
            "Credentials JSON",
            "TRAE app (Global)",
            "Select or paste a TRAE Global credential file to import the account.",
            "Region (optional, auto-detected)",
        ],
        "zh-Hant" => [
            "瀏覽器 PKCE 登入",
            "在瀏覽器開啟 TRAE 國際版（trae.ai）完成授權後將自動回傳登入結果；遠端存取面板且未自動返回時，按提示貼上回呼網址即可。",
            "貼上憑證",
            "匯入憑證 JSON",
            "填寫 Access Token 即可新增帳號；一併填寫 Refresh Token 與裝置金鑰時支援自動續期。",
            "憑證 JSON",
            "TRAE 應用（國際版）",
            "選擇或貼上 TRAE 國際版憑證檔案即可匯入帳號。",
            "區域（可選，預設自動識別）",
        ],
        "ja" => [
            "ブラウザ PKCE ログイン",
            "ブラウザで TRAE グローバル版（trae.ai）の認証を完了すると自動的にログインが完了します。リモート画面で自動的に戻らない場合はコールバック URL を貼り付けてください。",
            "認証情報を貼り付け",
            "認証 JSON を取り込む",
            "Access Token を入力してアカウントを追加できます。Refresh Token とデバイス鍵を入力すると自動更新に対応します。",
            "認証 JSON",
            "TRAE アプリ（グローバル）",
            "TRAE グローバル版の認証ファイルを選択または貼り付けて取り込めます。",
            "リージョン（任意・自動判定）",
        ],
        "ko" => [
            "브라우저 PKCE 로그인",
            "브라우저에서 TRAE 글로벌(trae.ai) 인증을 완료하면 자동으로 로그인이 완료됩니다. 원격 패널에서 자동으로 돌아오지 않으면 콜백 URL을 붙여넣으세요.",
            "인증 정보 붙여넣기",
            "인증 JSON 가져오기",
            "Access Token을 입력해 계정을 추가할 수 있으며, Refresh Token과 기기 키를 함께 입력하면 자동 갱신을 지원합니다.",
            "인증 JSON",
            "TRAE 앱(글로벌)",
            "TRAE 글로벌 인증 파일을 선택하거나 붙여넣어 계정을 가져올 수 있습니다.",
            "리전(선택 사항, 자동 감지)",
        ],
        "pt-BR" => [
            "Login PKCE no navegador",
            "Abra a página oficial do TRAE Global (trae.ai) no navegador para autorizar e concluir o login automaticamente; no acesso remoto ao painel, cole a URL de callback caso não retorne automaticamente.",
            "Colar credenciais",
            "Importar credenciais JSON",
            "Informe o Access Token para adicionar a conta; inclua o Refresh Token e as chaves do dispositivo para ativar a renovação automática.",
            "Credenciais JSON",
            "Aplicativo TRAE (Global)",
            "Selecione ou cole um arquivo de credenciais do TRAE Global para importar a conta.",
            "Região (opcional, detecção automática)",
        ],
        _ => [
            "浏览器 PKCE 登录",
            WEB,
            "粘贴凭据",
            "导入凭据 JSON",
            "填写 Access Token 即可添加账号；一并填写 Refresh Token 与设备密钥时支持自动续期。",
            "凭据 JSON",
            "TRAE 应用（国际版）",
            "选择或粘贴 TRAE 国际版凭据文件即可导入账号；包含完整登录信息时支持自动续期。",
            "区域（可选，默认自动识别）",
        ],
    }
}

pub fn web(locale: &str) -> &'static str {
    texts(locale)[1]
}

pub fn web_title(locale: &str) -> &'static str {
    texts(locale)[0]
}

pub fn methods(locale: &str) -> Value {
    let t = texts(locale);
    let variants = json!([
        { "value": "intl", "label": "TRAE IDE (Global)" },
        { "value": "solo-intl", "label": "TRAE SOLO (Global)" }
    ]);
    let regions = json!([
        { "value": "auto", "label": "Auto (SG / US)" },
        { "value": "SG", "label": "SG (Singapore)" },
        { "value": "US", "label": "US (Virginia)" }
    ]);
    json!({
        "methods": [
            {
                "methodIndex": 0,
                "type": "oauth",
                "label": t[0],
                "instructions": t[1],
                "prompts": [
                    { "key": "variant", "type": "select", "label": t[6], "default": "intl", "options": variants }
                ],
                "browserMode": "external",
                "manualCallback": true,
                "callbackInput": "url",
                "validatesCallback": true
            },
            {
                "methodIndex": 1,
                "type": "api",
                "label": t[2],
                "instructions": t[4],
                "prompts": [
                    { "key": "accessToken", "type": "text", "label": "accessToken", "secret": true, "optional": true },
                    { "key": "refreshToken", "type": "text", "label": "refreshToken", "secret": true, "optional": true },
                    { "key": "uid", "type": "text", "label": "uid", "optional": true },
                    { "key": "region", "type": "select", "label": t[8], "default": "auto", "options": regions },
                    { "key": "deviceId", "type": "text", "label": "deviceId", "secret": true, "optional": true },
                    { "key": "machineId", "type": "text", "label": "machineId", "secret": true, "optional": true },
                    { "key": "authClientId", "type": "text", "label": "authClientId", "optional": true },
                    { "key": "variant", "type": "select", "label": t[6], "default": "intl", "options": variants },
                    { "key": "devicePublicKey", "type": "text", "label": "Device public key (PEM)", "secret": true, "optional": true },
                    { "key": "devicePrivateKey", "type": "text", "label": "Device private key (PEM)", "secret": true, "optional": true }
                ]
            },
            {
                "methodIndex": 2,
                "type": "api",
                "label": t[3],
                "instructions": t[7],
                "prompts": [
                    { "key": "credentialJson", "type": "text", "label": t[5], "secret": true }
                ]
            }
        ]
    })
}

#[cfg(test)]
mod tests {
    use super::methods;
    use std::collections::HashSet;

    #[test]
    fn select_prompts_have_non_empty_unique_values_and_valid_defaults() {
        for locale in ["zh-CN", "en", "zh-Hant", "ja", "ko", "pt-BR"] {
            let schema = methods(locale);
            let list = schema["methods"]
                .as_array()
                .expect("methods should be an array");
            let mut saw_region = false;
            for method in list {
                let prompts = method["prompts"]
                    .as_array()
                    .expect("prompts should be an array");
                for prompt in prompts {
                    if prompt["type"].as_str() != Some("select") {
                        continue;
                    }
                    let key = prompt["key"].as_str().unwrap_or("");
                    let options = prompt["options"]
                        .as_array()
                        .expect("select prompt must have options");
                    assert!(!options.is_empty(), "select {key} must have options");

                    let mut seen = HashSet::new();
                    for option in options {
                        let value = option["value"]
                            .as_str()
                            .expect("option value must be a string");
                        assert!(
                            !value.trim().is_empty(),
                            "select {key} in locale {locale} has empty option value"
                        );
                        assert!(
                            seen.insert(value),
                            "select {key} in locale {locale} has duplicate option value {value}"
                        );
                    }

                    let default = prompt["default"]
                        .as_str()
                        .expect("select prompt must have string default");
                    assert!(
                        !default.trim().is_empty() && seen.contains(default),
                        "select {key} in locale {locale} has invalid default {default:?}"
                    );

                    if key == "region" {
                        saw_region = true;
                        assert_eq!(default, "auto");
                        assert!(seen.contains("auto"));
                        assert!(seen.contains("SG"));
                        assert!(seen.contains("US"));
                    }
                }
            }
            assert!(saw_region, "locale {locale} missing region select prompt");
        }
    }
}
