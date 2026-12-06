pub const PROVIDER: &str = "dumate";
pub const WEB: &str = "https://www.dumate.cn";
pub const WEB_BAIDU: &str = "https://dumate.baidu.com";
pub const CONSOLE: &str = "https://console.bce.baidu.com";
pub const GATEWAY: &str = "https://dumate-svc.baidu.com";
pub const LOGIN: &str =
    "https://login.bce.baidu.com/?from=oa_dumate&redirect=https%3A%2F%2Fconsole.bce.baidu.com%2F";
pub const USER: &str = "/api/dumate/user/info";
pub const TOKEN: &str = "/api/dumate/app/token/get";
pub const QUOTA: &str =
    "/api/dumate/points/quota_overview?clientType=desktop&timezone=Asia%2FShanghai&ignoreLoginBonus=true";
pub const BONUS_INFO: &str = "/api/dumate/points/loginBonusInfo";
pub const BONUS: &str = "/api/dumate/points/loginBonus";
pub const TASKS: &str = "/api/dumate/activity/growth-plan/tasks";
pub const DRAW_STATUS: &str = "/api/dumate/activity/growth-plan/draw/status";
pub const CHAT: &str = "/gateway/apis/v1/chat/completions";
pub const QIANFAN_CHAT: &str = "/gateway/v2/chat/completions";
pub const IMAGE: &str = "/gateway/v2/tools/dumate/image_generate_v3/async";
