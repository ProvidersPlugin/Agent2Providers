//! TRAE 国际版（trae.ai）端点定义，支持新加坡（SG）与美东（US）两个区域部署。
//! 绝不混入国内版 `.cn` 域名；国际版无每日签到接口。

use agent2api_wasm_sdk::Value;

pub const WEB: &str = "https://www.trae.ai";
pub const ACCOUNT: &str = "https://growsg-normal.trae.ai";
pub const AGENT_SG: &str = "https://coresg-normal.trae.ai";
pub const AGENT_US: &str = "https://coreva-normal.trae.ai";
pub const PAY_SG: &str = "https://api-sg-central.trae.ai";
pub const PAY_US: &str = "https://api-us-east.trae.ai";

pub const ACCOUNT_ORIGINS: [&str; 4] = [ACCOUNT, PAY_SG, PAY_US, WEB];
pub const CHAT: &str = "/api/agent/v3/llm_utils_chat";
pub const MODELS: &str = "/api/ide/v1/get_detail_param";
pub const BATCH_MODELS: &str = "/api/ide/v1/batch_get_detail_param";
pub const EXCHANGE: &str = "/trae/api/v3/oauth/ExchangeToken";
pub const REFRESH: &str = "/cloudide/api/v3/trae/oauth/ExchangeToken";
pub const PROFILE: &str = "/cloudide/api/v3/trae/GetUserInfo";
pub const ENT_USAGE: &str = "/trae/api/v1/pay/user_current_entitlement_list";
pub const CALLBACK_PATH: &str = "/authorize";

pub const IDE_VERSION: &str = "0.1.69";
pub const AUTH_IDE_VERSION: &str = "3.5.51";
pub const VERSION_CODE: &str = "20260917";
pub const PLUGIN_VERSION: &str = "2.3.62834";
pub const APP_ID: &str = "6eefa01c-1036-4c7e-9ca5-d891f63bfcd8";
pub const IDE_CLIENT: &str = "ono9krqynydwx5";
pub const SOLO_CLIENT: &str = "en1oxy7wnw8j9n";

pub fn client_id(variant: &str) -> &'static str {
    if variant == "solo-intl" {
        SOLO_CLIENT
    } else {
        IDE_CLIENT
    }
}

pub fn platform_code(variant: &str) -> &'static str {
    if variant == "solo-intl" {
        "SOLO_PC"
    } else {
        "IDE_PC"
    }
}

pub fn is_us_region(secret: &Value) -> bool {
    let region = super::credentials::region(secret).to_ascii_uppercase();
    if region == "US"
        || region.starts_with("US-")
        || region.starts_with("US_")
        || region.starts_with("US ")
    {
        return true;
    }
    let host = secret["apiHost"]
        .as_str()
        .unwrap_or("")
        .to_ascii_lowercase();
    host.contains("coreva") || host.contains("api-us")
}

pub fn agent_host(secret: &Value) -> &'static str {
    if is_us_region(secret) {
        AGENT_US
    } else {
        AGENT_SG
    }
}

pub fn pay_host(secret: &Value) -> &'static str {
    if is_us_region(secret) {
        PAY_US
    } else {
        PAY_SG
    }
}

#[cfg(test)]
mod tests {
    use super::{agent_host, is_us_region, AGENT_SG, AGENT_US};
    use agent2api_wasm_sdk::json;

    #[test]
    fn auto_region_falls_back_to_host_or_sg() {
        assert!(!is_us_region(&json!({ "region": "auto" })));
        assert_eq!(agent_host(&json!({ "region": "auto" })), AGENT_SG);
        assert!(is_us_region(&json!({
            "region": "auto",
            "apiHost": "https://coreva-normal.trae.ai"
        })));
        assert_eq!(
            agent_host(&json!({
                "region": "AUTO",
                "apiHost": "https://coreva-normal.trae.ai"
            })),
            AGENT_US
        );
    }
}
