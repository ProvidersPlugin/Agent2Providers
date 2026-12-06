//! 维护任务：检查官方 Antigravity CLI (`agy`) 状态与一键下载官方托管副本。

use super::settings;
use agent2api_wasm_sdk::{antigravity_acp, json, tasks, Error, Result, Value};

const TASK_CHECK_CLI: &str = "check_cli";
const TASK_INSTALL_CLI: &str = "install_cli";

pub fn list() -> Value {
    json!([
        tasks::Task {
            id: TASK_CHECK_CLI.into(),
            label: "检测官方 agy CLI 状态".into(),
            enabled: false,
            times: Vec::new(),
            interval_ms: Some(24 * 60 * 60 * 1000),
            utc_offset_minutes: 0,
            checkin: false,
            legacy_config: None,
        },
        tasks::Task {
            id: TASK_INSTALL_CLI.into(),
            label: "下载安装 / 更新官方 agy CLI".into(),
            enabled: false,
            times: Vec::new(),
            interval_ms: Some(7 * 24 * 60 * 60 * 1000),
            utc_offset_minutes: 0,
            checkin: false,
            legacy_config: None,
        },
    ])
}

pub fn categories() -> Value {
    json!({
        TASK_CHECK_CLI: tasks::Category::Maintenance,
        TASK_INSTALL_CLI: tasks::Category::Maintenance,
    })
}

pub fn run(params: &Value) -> Result<Value> {
    let task_id = params["task"]
        .as_str()
        .or_else(|| params["id"].as_str())
        .unwrap_or("");
    match task_id {
        TASK_CHECK_CLI => {
            let status = antigravity_acp::status(settings::agy_path().as_deref())?;
            if status["available"] == true {
                let version = status["version"].as_str().unwrap_or("未知版本");
                let path = status["path"].as_str().unwrap_or("");
                Ok(tasks::result(
                    true,
                    &format!("官方 Antigravity CLI 已就绪（v{version}）：{path}"),
                ))
            } else {
                let msg = status["message"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .unwrap_or("未检测到官方 Antigravity CLI (agy)");
                Ok(tasks::result(false, msg))
            }
        }
        TASK_INSTALL_CLI => {
            let installed = antigravity_acp::install()?;
            let version = installed["version"].as_str().unwrap_or("最新版本");
            let path = installed["path"].as_str().unwrap_or("");
            Ok(tasks::result(
                true,
                &format!("已下载并校验官方 Antigravity CLI（v{version}）：{path}"),
            ))
        }
        _ => Err(Error::unsupported()),
    }
}
