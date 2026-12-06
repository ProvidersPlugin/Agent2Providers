//! 声明式登录方法（官方 `agy` Google OAuth + 兼容导入旧 refresh token / 官方令牌 JSON）。

use agent2api_wasm_sdk::{json, Value};

pub fn instructions(locale: &str) -> &'static str {
    match locale {
        "en" => "Sign in on the official Google page opened by Antigravity CLI (agy), then paste the full final antigravity.google/oauth-callback URL (recommended) or authorization code.",
        "zh-Hant" => "在官方 Antigravity CLI (agy) 發起的 Google 頁面完成登入，然後貼上最終停留的 antigravity.google/oauth-callback 完整網址（推薦）或授權碼。",
        "ja" => "公式 Antigravity CLI (agy) が発行した Google ページでログインし、最終的な antigravity.google/oauth-callback の完全な URL（推奨）または認証コードを貼り付けてください。",
        "ko" => "공식 Antigravity CLI(agy)가 연 Google 페이지에서 로그인한 뒤 최종 antigravity.google/oauth-callback 전체 URL(권장) 또는 인증 코드를 붙여넣으세요.",
        "pt-BR" => "Faça login na página oficial do Google gerada pela CLI Antigravity (agy) e cole a URL completa de antigravity.google/oauth-callback (recomendado) ou o código de autorização.",
        _ => "在官方 Antigravity CLI (agy) 发起的 Google 页面完成登录，然后粘贴最终停留的 antigravity.google/oauth-callback 完整地址（推荐）或页面显示的授权码。",
    }
}

pub fn methods(locale: &str) -> Value {
    let t = match locale {
        "en" => [
            "Official CLI sign-in",
            "Import credentials",
            "Note",
            "Optional",
            "Optional account email (identity)",
            "Paste a Google refresh token (1//…) or an official antigravity-oauth-token JSON file content; verified via official agy CLI.",
            "Google refresh token or antigravity-oauth-token JSON",
        ],
        "zh-Hant" => [
            "官方 CLI 登入",
            "匯入憑證",
            "備註名",
            "選填",
            "帳號信箱（選填，用於識別帳號）",
            "貼上舊版 Google Refresh Token（1// 開頭）或官方 antigravity-oauth-token JSON 內容，將透過官方 agy 驗證並啟用。",
            "Google refresh token 或官方令牌 JSON",
        ],
        "ja" => [
            "公式 CLI ログイン",
            "認証情報をインポート",
            "メモ",
            "任意",
            "アカウントのメール（任意、識別用）",
            "Google Refresh Token（1//…）または公式 antigravity-oauth-token JSON を貼り付けてください。公式 agy で検証されます。",
            "Google refresh token または公式トークン JSON",
        ],
        "ko" => [
            "공식 CLI 로그인",
            "자격 증명 가져오기",
            "메모",
            "선택 사항",
            "계정 이메일 (선택, 계정 식별용)",
            "Google Refresh Token(1//…) 또는 공식 antigravity-oauth-token JSON 내용을 붙여넣으세요. 공식 agy CLI로 검증됩니다.",
            "Google refresh token 또는 공식 토큰 JSON",
        ],
        "pt-BR" => [
            "Login oficial via CLI",
            "Importar credenciais",
            "Nota",
            "Opcional",
            "E-mail da conta (opcional, identificação)",
            "Cole um Google Refresh Token (1//…) ou o conteúdo JSON de antigravity-oauth-token; será validado pela CLI oficial agy.",
            "Google refresh token ou JSON oficial do token",
        ],
        _ => [
            "官方 CLI 登录",
            "导入凭据",
            "备注名",
            "可选",
            "账号邮箱（选填，用于识别账号）",
            "粘贴旧版 Google Refresh Token（1// 开头）或官方 antigravity-oauth-token JSON 内容，将通过官方 agy 校验并无缝启用。",
            "Google refresh token 或官方令牌 JSON",
        ],
    };
    let name = json!({ "key": "name", "type": "text", "label": t[2], "placeholder": t[3], "optional": true });
    json!({
        "methods": [
            {
                "methodIndex": 0,
                "type": "oauth",
                "label": t[0],
                "instructions": instructions(locale),
                "prompts": [name],
                "manualCallback": true,
                "callbackInput": "url",
                "validatesCallback": true,
                "browserMode": "external"
            },
            {
                "methodIndex": 1,
                "type": "api",
                "label": t[1],
                "instructions": t[5],
                "prompts": [
                    { "key": "refreshToken", "type": "text", "label": t[6], "placeholder": "1//… 或 {\"token\":…}", "secret": true },
                    { "key": "email", "type": "text", "label": t[4], "placeholder": t[3], "optional": true },
                    name
                ]
            }
        ]
    })
}
