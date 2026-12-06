//! Antigravity 声明式设置：官方 `agy` 路径覆盖与最小化角色开关。

use agent2api_wasm_sdk::{json, settings, Value};

pub const KEY_AGY_PATH: &str = "agyPath";
pub const KEY_MINIMAL_AGENT: &str = "minimalAgent";

pub fn group() -> settings::Group {
    settings::Group::new(json!({
        "zh-CN": "Antigravity（官方 ACP）",
        "zh-Hant": "Antigravity（官方 ACP）",
        "en": "Antigravity (Official ACP)",
        "ja": "Antigravity（公式 ACP）",
        "ko": "Antigravity (공식 ACP)",
        "pt-BR": "Antigravity (ACP Oficial)"
    }))
}

pub fn schema() -> settings::Schema {
    let mut agy_path = settings::Field::new(
        KEY_AGY_PATH,
        json!({
            "zh-CN": "官方 agy 可执行文件路径",
            "zh-Hant": "官方 agy 執行檔路徑",
            "en": "Official agy executable path",
            "ja": "公式 agy 実行ファイルのパス",
            "ko": "공식 agy 실행 파일 경로",
            "pt-BR": "Caminho do executável oficial agy"
        }),
        "string",
        Value::Null,
    );
    agy_path.trim = true;
    agy_path.empty_is_default = true;
    agy_path.max_length = Some(1024);
    agy_path.description = json!({
        "zh-CN": "留空时自动发现本机或托管安装的官方 Antigravity CLI (agy)；Windows 会强制校验 Google LLC 数字签名。",
        "zh-Hant": "留空時自動偵測本機或託管安裝的官方 Antigravity CLI (agy)；Windows 會強制驗證 Google LLC 數位簽章。",
        "en": "Leave empty to auto-discover local or managed official Antigravity CLI (agy); Windows enforces Google LLC Authenticode verification.",
        "ja": "空欄の場合はローカルまたは管理下の公式 Antigravity CLI (agy) を自動検出します。Windows では Google LLC の署名検証を行います。",
        "ko": "비워 두면 로컬 또는 관리되는 공식 Antigravity CLI(agy)를 자동 탐지하며 Windows에서는 Google LLC 서명을 검증합니다.",
        "pt-BR": "Deixe em branco para detectar automaticamente a CLI oficial Antigravity (agy); no Windows a assinatura Google LLC é verificada."
    });

    let mut minimal_agent = settings::Field::new(
        KEY_MINIMAL_AGENT,
        json!({
            "zh-CN": "精简官方默认系统提示词",
            "zh-Hant": "精簡官方預設系統提示詞",
            "en": "Minimal ACP agent prompt",
            "ja": "公式デフォルトのシステム指示を省略",
            "ko": "기본 에이전트 프롬프트 최소화",
            "pt-BR": "Prompt mínimo do agente ACP"
        }),
        "boolean",
        json!(true),
    );
    minimal_agent.description = json!({
        "zh-CN": "默认开启：去掉 agy 自带的大段编码提示词，以客户端自己的指令和工具为准，大幅节省输入消耗。",
        "zh-Hant": "預設開啟：去除 agy 內建的冗長編碼提示詞，以用戶端自身的指令與工具為準，顯著降低輸入消耗。",
        "en": "Enabled by default: strips agy's large built-in coding prompt so only the client's system prompt and tools are sent.",
        "ja": "既定で有効：agy 組み込みの長大なコーディング用プロンプトを省き、クライアント側の指示とツールのみを使用します。",
        "ko": "기본 활성화: agy 기본 코딩 프롬프트를 생략하여 클라이언트 지침과 도구만 전달하고 입력 토큰을 절약합니다.",
        "pt-BR": "Ativado por padrão: remove o longo prompt interno do agy e envia apenas as instruções e ferramentas do cliente."
    });

    let mut schema = settings::Schema::new(
        json!({
            "zh-CN": "Antigravity ACP 设置",
            "zh-Hant": "Antigravity ACP 設定",
            "en": "Antigravity ACP Settings",
            "ja": "Antigravity ACP 設定",
            "ko": "Antigravity ACP 설정",
            "pt-BR": "Configurações Antigravity ACP"
        }),
        vec![agy_path, minimal_agent],
    );
    schema.description = json!({
        "zh-CN": "对话、模型列表、额度查询与账号登录均通过官方未修改的 Antigravity CLI (agy) 执行。",
        "zh-Hant": "對話、模型清單、額度查詢與帳號登入皆透過官方未修改的 Antigravity CLI (agy) 執行。",
        "en": "Chat, model catalog, quota checks, and sign-in all run through the unmodified official Antigravity CLI (agy).",
        "ja": "チャット、モデル一覧、クォータ照会、ログインはすべて公式の Antigravity CLI (agy) を経由します。",
        "ko": "대화, 모델 목록, 할당량 조회, 로그인 모두 수정되지 않은 공식 Antigravity CLI(agy)를 통해 실행됩니다.",
        "pt-BR": "Chat, catálogo de modelos, consulta de cota e login rodam pela CLI oficial não modificada Antigravity (agy)."
    });
    schema
}

pub fn agy_path() -> Option<String> {
    settings::get(KEY_AGY_PATH)
        .ok()
        .and_then(|v| v.as_str().map(str::trim).map(str::to_string))
        .filter(|s| !s.is_empty())
}

pub fn minimal_agent() -> bool {
    settings::get(KEY_MINIMAL_AGENT)
        .ok()
        .and_then(|v| v.as_bool())
        .unwrap_or(true)
}
