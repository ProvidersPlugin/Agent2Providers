use serde::{Deserialize, Serialize};
use crate::{json, Value};

pub const CAPABILITY: &str = "login.sms.v1";
pub const SEND: &str = "login.sms.send";
pub const VERIFY: &str = "login.sms.verify";

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Config {
    pub phone_label: String,
    pub phone_placeholder: String,
    pub country_codes: Vec<CountryCode>,
    pub phone_min_length: usize,
    pub phone_max_length: usize,
    pub code_min_length: usize,
    pub code_max_length: usize,
    pub resend_after_seconds: u64,
    pub expires_after_seconds: u64,
}

#[derive(Clone, Deserialize, Serialize)]
pub struct CountryCode { pub value: String, pub label: String }

#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Request {
    pub method_index: u64,
    pub phone: String,
    pub country_code: String,
    #[serde(default)]
    pub code: String,
    #[serde(default)]
    pub ticket: Value,
    #[serde(default)]
    pub captcha: Value,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Challenge {
    Geetest { gt: String, challenge: String, success: bool, new_captcha: bool },
    Alicom4 { #[serde(rename = "captchaId")] captcha_id: String },
    Aliyun {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        protocol: Option<String>,
        prefix: String,
        #[serde(rename = "sceneId")]
        scene_id: String,
        region: String,
    },
    Tcaptcha {
        #[serde(rename = "appId")]
        app_id: String,
        #[serde(default, rename = "aidEncrypted", skip_serializing_if = "Option::is_none")]
        aid_encrypted: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        region: Option<String>,
    },
    Geetest4 {
        #[serde(rename = "captchaId")]
        captcha_id: String,
        #[serde(default, rename = "riskType", skip_serializing_if = "Option::is_none")]
        risk_type: Option<String>,
    },
    Yidun {
        #[serde(rename = "captchaId")]
        captcha_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mode: Option<String>,
    },
    Dingxiang {
        #[serde(rename = "appId")]
        app_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        style: Option<String>,
    },
    Turnstile {
        #[serde(rename = "siteKey")]
        site_key: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        action: Option<String>,
        #[serde(default, rename = "cData", skip_serializing_if = "Option::is_none")]
        c_data: Option<String>,
    },
    Recaptcha {
        #[serde(rename = "siteKey")]
        site_key: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mirror: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        size: Option<String>,
    },
    Hcaptcha {
        #[serde(rename = "siteKey")]
        site_key: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        size: Option<String>,
    },
    External { url: String },
}

pub fn method(index: u64, label: &str, config: Config) -> Value {
    json!({ "methodIndex": index, "type": "sms", "label": label, "prompts": [],
        "browserMode": "none", "sms": config })
}

pub fn method_with_challenge(index: u64, label: &str, config: Config, challenge: Challenge) -> Value {
    let mut method = method(index, label, config);
    if let Some(sms) = method.get_mut("sms").and_then(Value::as_object_mut) {
        sms.insert("challenge".into(), serde_json::to_value(challenge).unwrap_or(Value::Null));
    }
    method
}

/// Ticket is private to the plugin and host; it is never rendered or merged into user input.
pub fn sent(ticket: Value, retry_after_seconds: u64, expires_after_seconds: u64) -> Value {
    json!({ "status": "sent", "ticket": ticket, "retryAfterSeconds": retry_after_seconds,
        "expiresAfterSeconds": expires_after_seconds })
}

pub fn captcha(ticket: Value, challenge: Challenge) -> Value {
    json!({ "status": "captcha", "ticket": ticket, "challenge": challenge })
}

pub fn verify_captcha(ticket: Value, challenge: Challenge, message: &str) -> Value {
    json!({ "status": "captcha", "ticket": ticket, "challenge": challenge, "message": message })
}
