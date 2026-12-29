//! CatPaw 余额不足「假 200 助手正文」的精确识别与发头前预检。
//! 仅在纯文本、无思考、无工具调用且短正文命中 CatPaw 官方购点提示特征时触发，
//! 避免误伤正常问答，也避免把充值提示作为 200 正文下发给客户端或写进会话历史。

use agent2api_wasm_sdk::Error;

use crate::{errors, stream::ParsedTurn};

const MAX_NOTICE_CHARS: usize = 512;
const CATPAW_BILLING_DOMAIN: &str = "credit.catpaw.meituan.com";
const BALANCE_PHRASES: &[&str] = &[
    "余额不足",
    "积分不足",
    "insufficient balance",
    "insufficient credit",
];
const OPENING_PREFIXES: &[&str] = &[
    "当前余额不足",
    "当前积分不足",
    "余额不足",
    "积分不足",
    "insufficient balance",
    "insufficient credit",
];

pub(super) fn is_notice_text(text: &str) -> bool {
    let trimmed = text.trim();
    if trimmed.is_empty() || trimmed.chars().count() > MAX_NOTICE_CHARS {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    let has_balance = BALANCE_PHRASES.iter().any(|phrase| lower.contains(phrase));
    let has_domain = lower.contains(CATPAW_BILLING_DOMAIN);
    let has_official_sentence = trimmed.contains("当前余额不足以完成本次操作")
        && trimmed.contains("去购买更多")
        && trimmed.contains("即可继续使用全部功能");
    (has_balance && has_domain) || has_official_sentence
}

pub(super) fn is_notice(text: &str, reasoning: &str, has_tools: bool) -> bool {
    !has_tools && reasoning.trim().is_empty() && is_notice_text(text)
}

/// 决定发头前是否继续暂存增量：
/// - 只要出现思考内容、工具调用、或首段已不可能构成官方余额提示，立刻放行（零额外延迟）；
/// - 若首段仍是已知余额提示开头（含跨过句号边界的后续分片），在 512 字内暂存等待完整收尾再裁决。
pub(super) fn should_hold(text: &str, reasoning: &str, has_tools: bool) -> bool {
    if has_tools || !reasoning.is_empty() {
        return false;
    }
    let trimmed = text.trim_start();
    if trimmed.is_empty() {
        return true;
    }
    if trimmed.chars().count() > MAX_NOTICE_CHARS {
        return false;
    }
    if is_notice_text(trimmed) {
        return true;
    }
    let lower = trimmed.to_ascii_lowercase();
    OPENING_PREFIXES
        .iter()
        .any(|prefix| prefix.starts_with(&lower) || lower.starts_with(prefix))
}

pub(super) fn is_notice_turn(parsed: &ParsedTurn) -> bool {
    let has_tools = parsed.message["tool_calls"]
        .as_array()
        .is_some_and(|calls| !calls.is_empty());
    let reasoning = parsed.message["reasoning_content"].as_str().unwrap_or("");
    let text = parsed.message["content"].as_str().unwrap_or("");
    is_notice(text, reasoning, has_tools)
}

pub(super) fn error() -> Error {
    Error::http(402, "CatPaw 当前账号余额不足，请检查可用积分或切换其他账号")
        .with_code(errors::BALANCE)
}

#[cfg(test)]
mod tests {
    use super::*;

    const OFFICIAL_NOTICE: &str =
        "当前余额不足以完成本次操作。[去购买更多](https://credit.catpaw.meituan.com/#/plan)，即可继续使用全部功能。";

    #[test]
    fn matches_official_catpaw_balance_notices() {
        assert!(is_notice(OFFICIAL_NOTICE, "", false));
        assert!(is_notice(
            "当前余额不足以完成本次操作。去购买更多，即可继续使用全部功能。",
            "",
            false
        ));
        assert!(is_notice(
            "Insufficient balance. Visit https://credit.catpaw.meituan.com/#/plan to recharge.",
            "",
            false
        ));
    }

    #[test]
    fn ignores_normal_replies_reasoning_tools_and_long_text() {
        assert!(!is_notice("当前余额不足，请去充值后再试。", "", false));
        assert!(!is_notice("Insufficient balance, please top up.", "", false));
        assert!(!is_notice(OFFICIAL_NOTICE, "先思考一下", false));
        assert!(!is_notice(OFFICIAL_NOTICE, "", true));
        let long = format!("{OFFICIAL_NOTICE}{}", "正常解释。".repeat(200));
        assert!(!is_notice(&long, "", false));
    }

    #[test]
    fn hold_releases_normal_text_immediately_and_survives_punctuation_splits() {
        assert!(!should_hold("你好", "", false));
        assert!(!should_hold("Hello world", "", false));
        assert!(should_hold("", "", false));
        assert!(should_hold("当", "", false));
        assert!(!should_hold("当然可以", "", false));
        // 关键边界：第 14 字带句号分片时仍继续暂存，不提前泄漏假 200 首帧
        assert!(should_hold("当前余额不足以完成本次操作。", "", false));
        assert!(should_hold(OFFICIAL_NOTICE, "", false));
        // 超过 512 字或出现思考/工具调用立刻放行
        assert!(!should_hold("当前余额不足", "思考中", false));
        assert!(!should_hold("当前余额不足", "", true));
        let long = format!("当前余额不足，{}", "说明".repeat(300));
        assert!(!should_hold(&long, "", false));
    }
}
