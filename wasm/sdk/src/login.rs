pub mod sms;
pub mod managed;
mod methods;
pub use methods::prepare_methods;

use serde::{Deserialize, Serialize};
use crate::{json, Value};

#[derive(Clone, Deserialize, Serialize)]
pub struct Field {
    pub key: String,
    pub label: String,
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default)]
    pub secret: bool,
    #[serde(default)]
    pub optional: bool,
    #[serde(default)]
    pub options: Vec<OptionItem>,
}
#[derive(Clone, Deserialize, Serialize)]
pub struct OptionItem { pub value: String, pub label: String }
#[derive(Clone, Deserialize, Serialize)]
pub struct Geetest { pub gt: String, pub challenge: String, pub success: bool, pub new_captcha: bool }

#[derive(Clone, Deserialize, Serialize)]
pub struct Alicom4 {
    pub engine: String,
    #[serde(rename = "captchaId")]
    pub captcha_id: String,
}

#[derive(Clone, Deserialize, Serialize)]
pub struct AliyunCaptcha {
    pub engine: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protocol: Option<String>,
    pub prefix: String,
    #[serde(rename = "sceneId")]
    pub scene_id: String,
    pub region: String,
}

#[derive(Clone, Deserialize, Serialize)]
pub struct Tcaptcha {
    pub engine: String,
    #[serde(rename = "appId")]
    pub app_id: String,
    #[serde(default, rename = "aidEncrypted", skip_serializing_if = "Option::is_none")]
    pub aid_encrypted: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub region: Option<String>,
}

#[derive(Clone, Deserialize, Serialize)]
pub struct Geetest4 {
    pub engine: String,
    #[serde(rename = "captchaId")]
    pub captcha_id: String,
    #[serde(default, rename = "riskType", skip_serializing_if = "Option::is_none")]
    pub risk_type: Option<String>,
}

#[derive(Clone, Deserialize, Serialize)]
pub struct Yidun {
    pub engine: String,
    #[serde(rename = "captchaId")]
    pub captcha_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
}

#[derive(Clone, Deserialize, Serialize)]
pub struct Dingxiang {
    pub engine: String,
    #[serde(rename = "appId")]
    pub app_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub style: Option<String>,
}

#[derive(Clone, Deserialize, Serialize)]
pub struct Turnstile {
    pub engine: String,
    #[serde(rename = "siteKey")]
    pub site_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action: Option<String>,
    #[serde(default, rename = "cData", skip_serializing_if = "Option::is_none")]
    pub c_data: Option<String>,
}

#[derive(Clone, Deserialize, Serialize)]
pub struct Recaptcha {
    pub engine: String,
    #[serde(rename = "siteKey")]
    pub site_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mirror: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<String>,
}

#[derive(Clone, Deserialize, Serialize)]
pub struct Hcaptcha {
    pub engine: String,
    #[serde(rename = "siteKey")]
    pub site_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<String>,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(untagged)]
pub enum Captcha {
    Geetest(Geetest),
    Alicom4(Alicom4),
    Aliyun(AliyunCaptcha),
    Tcaptcha(Tcaptcha),
    Geetest4(Geetest4),
    Yidun(Yidun),
    Dingxiang(Dingxiang),
    Turnstile(Turnstile),
    Recaptcha(Recaptcha),
    Hcaptcha(Hcaptcha),
}

impl Captcha {
    pub fn alicom4(captcha_id: impl Into<String>) -> Self {
        Self::Alicom4(Alicom4 { engine: "alicom4".into(), captcha_id: captcha_id.into() })
    }
    pub fn aliyun(
        prefix: impl Into<String>,
        scene_id: impl Into<String>,
        region: impl Into<String>,
        protocol: Option<&str>,
    ) -> Self {
        Self::Aliyun(AliyunCaptcha {
            engine: "aliyun".into(),
            protocol: protocol.map(str::to_string),
            prefix: prefix.into(),
            scene_id: scene_id.into(),
            region: region.into(),
        })
    }
    pub fn tcaptcha(
        app_id: impl Into<String>,
        aid_encrypted: Option<&str>,
        region: Option<&str>,
    ) -> Self {
        Self::Tcaptcha(Tcaptcha {
            engine: "tcaptcha".into(),
            app_id: app_id.into(),
            aid_encrypted: aid_encrypted.map(str::to_string),
            region: region.map(str::to_string),
        })
    }
    pub fn geetest4(captcha_id: impl Into<String>, risk_type: Option<&str>) -> Self {
        Self::Geetest4(Geetest4 {
            engine: "geetest4".into(),
            captcha_id: captcha_id.into(),
            risk_type: risk_type.map(str::to_string),
        })
    }
    pub fn yidun(captcha_id: impl Into<String>, mode: Option<&str>) -> Self {
        Self::Yidun(Yidun {
            engine: "yidun".into(),
            captcha_id: captcha_id.into(),
            mode: mode.map(str::to_string),
        })
    }
    pub fn dingxiang(app_id: impl Into<String>, style: Option<&str>) -> Self {
        Self::Dingxiang(Dingxiang {
            engine: "dingxiang".into(),
            app_id: app_id.into(),
            style: style.map(str::to_string),
        })
    }
    pub fn turnstile(
        site_key: impl Into<String>,
        action: Option<&str>,
        c_data: Option<&str>,
    ) -> Self {
        Self::Turnstile(Turnstile {
            engine: "turnstile".into(),
            site_key: site_key.into(),
            action: action.map(str::to_string),
            c_data: c_data.map(str::to_string),
        })
    }
    pub fn recaptcha(
        site_key: impl Into<String>,
        mirror: Option<&str>,
        size: Option<&str>,
    ) -> Self {
        Self::Recaptcha(Recaptcha {
            engine: "recaptcha".into(),
            site_key: site_key.into(),
            mirror: mirror.map(str::to_string),
            size: size.map(str::to_string),
        })
    }
    pub fn hcaptcha(site_key: impl Into<String>, size: Option<&str>) -> Self {
        Self::Hcaptcha(Hcaptcha {
            engine: "hcaptcha".into(),
            site_key: site_key.into(),
            size: size.map(str::to_string),
        })
    }
}

#[derive(Clone, Deserialize, Serialize)]
pub struct Qr {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(default, rename = "imageDataUrl", skip_serializing_if = "Option::is_none")]
    pub image_data_url: Option<String>,
    #[serde(rename = "expiresAt")]
    pub expires_at: i64,
}

impl Qr {
    pub fn text(content: impl Into<String>, expires_at: i64) -> Self {
        Self { url: None, text: Some(content.into()), image_data_url: None, expires_at }
    }
    pub fn url(url: impl Into<String>, expires_at: i64) -> Self {
        Self { url: Some(url.into()), text: None, image_data_url: None, expires_at }
    }
    pub fn image_data_url(data_url: impl Into<String>, expires_at: i64) -> Self {
        Self { url: None, text: None, image_data_url: Some(data_url.into()), expires_at }
    }
}

#[derive(Clone, Deserialize, Serialize)]
pub struct Interaction {
    pub id: String,
    pub title: String,
    pub message: String,
    pub fields: Vec<Field>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub captcha: Option<Captcha>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub qr: Option<Qr>,
}

pub fn desktop_method(index: u64, client: &str, locale: &str) -> Value {
    let (label, instructions) = match locale {
        "en" => ("Import local sign-in", format!("Imports the signed-in {client} account from the gateway computer. Sign in to the official client first.")),
        "ja" => ("ローカルログインを取り込む", format!("ゲートウェイのコンピューターでログイン済みの {client} クライアントからアカウントを取り込みます。先にクライアントでログインしてください。")),
        "ko" => ("로컬 로그인 가져오기", format!("게이트웨이 컴퓨터에 로그인된 {client} 클라이언트에서 계정을 가져옵니다. 먼저 클라이언트에 로그인하세요.")),
        "pt-BR" => ("Importar login local", format!("Importa a conta conectada no cliente {client} do computador do gateway. Entre primeiro no cliente oficial.")),
        "zh-Hant" => ("匯入本機登入態", format!("讀取閘道所在電腦上已登入的 {client} 用戶端帳號，請先在用戶端完成登入。")),
        _ => ("导入本机登录态", format!("读取网关所在电脑上已登录的 {client} 客户端账号，请先在客户端完成登录。")),
    };
    json!({ "methodIndex": index, "type": "desktop", "label": label, "instructions": instructions,
        "prompts": [], "localOnly": true, "browserMode": "none", "manualCallback": false, "callbackInput": "url" })
}

pub fn start(flow: &str, interaction: Interaction) -> Value {
    json!({ "flow": flow, "url": "", "poll_interval_ms": 1500, "instructions": interaction.message,
        "interaction": interaction })
}
pub fn pending(interaction: Option<Interaction>) -> Value { json!({ "state": "pending", "interaction": interaction }) }
pub fn done(account: Value) -> Value { json!({ "state": "done", "account": account }) }
