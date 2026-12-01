//! AutoClaw 国际版 2.6 连续签到卡片（/asset-operation/api/v1/checkin/{card,claim}）。
//! 读卡校验服务端 biz_date 与可见性，提交前持久保存幂等 client_request_id，领取后回读卡片确认生效。
use super::{account, client, errors, util};
use agent2api_wasm_sdk::{self as sdk, json, Error, Result, Value};

const CARD_PATH: &str = "/asset-operation/api/v1/checkin/card";
const CLAIM_PATH: &str = "/asset-operation/api/v1/checkin/claim";

const CODE_NOT_ELIGIBLE: i64 = 650_301;
const CODE_PROCESSING: i64 = 650_302;
const CODE_IDENTITY_UNAVAILABLE: i64 = 650_303;
const CODE_ALREADY_CLAIMED: i64 = 650_304;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CardPart {
    Claimed {
        credit: Option<i64>,
        streak: Option<u32>,
        server_verified: bool,
    },
    Done {
        credit: Option<i64>,
        streak: Option<u32>,
    },
    Ineligible {
        message: String,
    },
    Inactive,
    Pending {
        message: String,
    },
    DayNotTurned {
        biz_date: String,
    },
    Failed {
        message: String,
    },
}

impl CardPart {
    pub fn is_claimed(&self) -> bool {
        matches!(self, Self::Claimed { .. })
    }

    pub fn is_done(&self) -> bool {
        matches!(self, Self::Done { .. })
    }

    pub fn credit(&self) -> Option<i64> {
        match self {
            Self::Claimed { credit, .. } | Self::Done { credit, .. } => *credit,
            _ => None,
        }
    }

    pub fn streak(&self) -> Option<u32> {
        match self {
            Self::Claimed { streak, .. } | Self::Done { streak, .. } => *streak,
            _ => None,
        }
    }

    pub fn summary(&self) -> Option<String> {
        match self {
            Self::Claimed { credit, streak, .. } => {
                let mut text = match credit {
                    Some(points) if *points > 0 => format!("连续签到 +{points}"),
                    _ => "连续签到已领取".to_string(),
                };
                if let Some(days) = streak.filter(|days| *days > 0) {
                    text.push_str(&format!(" · 连签 {days} 天"));
                }
                Some(text)
            }
            Self::Done { credit, streak } => {
                let mut text = match credit {
                    Some(points) if *points > 0 => format!("连续签到已领（+{points}）"),
                    _ => "连续签到今日已领".to_string(),
                };
                if let Some(days) = streak.filter(|days| *days > 0) {
                    text.push_str(&format!(" · 连签 {days} 天"));
                }
                Some(text)
            }
            Self::Ineligible { message }
            | Self::Pending { message }
            | Self::Failed { message } => Some(message.clone()),
            Self::DayNotTurned { biz_date } => {
                Some(format!("连续签到尚未跨日（服务端日期 {biz_date}）"))
            }
            Self::Inactive => None,
        }
    }

    pub fn to_detail(&self) -> Value {
        match self {
            Self::Claimed {
                credit,
                streak,
                server_verified,
            } => json!({
                "outcome": "claimed",
                "credit": credit,
                "streak": streak,
                "serverVerified": server_verified,
            }),
            Self::Done { credit, streak } => json!({
                "outcome": "done",
                "credit": credit,
                "streak": streak,
            }),
            Self::Ineligible { message } => json!({ "outcome": "ineligible", "msg": message }),
            Self::Inactive => json!({ "outcome": "inactive" }),
            Self::Pending { message } => json!({ "outcome": "pending", "msg": message }),
            Self::DayNotTurned { biz_date } => {
                json!({ "outcome": "day_not_turned", "bizDate": biz_date })
            }
            Self::Failed { message } => json!({ "outcome": "failed", "msg": message }),
        }
    }
}

enum Envelope {
    Ok(Value),
    Refused(i64, String),
    Invalid(String),
}

enum CardRead {
    Hidden,
    DayNotTurned(String),
    Claimed {
        credit: Option<i64>,
        streak: Option<u32>,
    },
    Processing,
    Unclaimed {
        biz_date: String,
        streak: Option<u32>,
        projected_streak: Option<u32>,
    },
    Ineligible(String),
    Failed(String),
}

pub fn positive_points(value: &Value) -> Option<i64> {
    util::integer(value)
        .filter(|points| *points > 0)
        .or_else(|| {
            util::number(value)
                .filter(|points| *points > 0.0 && *points <= i64::MAX as f64)
                .map(|points| points.round() as i64)
                .filter(|points| *points > 0)
        })
}

fn positive_u32(value: &Value) -> Option<u32> {
    util::integer(value).and_then(|days| (days > 0).then(|| u32::try_from(days).ok()).flatten())
}

fn streak_days(streak: &Value) -> Option<u32> {
    positive_u32(&streak["current_streak_days"])
}

fn projected_streak_days(streak: &Value) -> Option<u32> {
    positive_u32(&streak["projected_current_streak_days"])
}

fn valid_iso_day(text: &str) -> bool {
    text.len() == 10
        && text.as_bytes().get(4) == Some(&b'-')
        && text.as_bytes().get(7) == Some(&b'-')
        && text
            .bytes()
            .enumerate()
            .all(|(i, b)| i == 4 || i == 7 || b.is_ascii_digit())
}

fn is_fatal_error(error: &Error) -> bool {
    error.code.as_deref() == Some("forbidden")
        || error.status == Some(401)
        || error.upstream_code.is_some_and(client::auth_code)
        || error.upstream_code == Some(410_004)
}

fn inspect_reply(reply: &client::Reply, what: &str) -> Result<Envelope> {
    let biz = errors::code(&reply.body);
    if biz == Some(410_004) {
        return Err(errors::failure(403, &reply.body));
    }
    if reply.status == 401 || biz.is_some_and(client::auth_code) {
        return Err(errors::failure(401, &reply.body));
    }
    if reply.status >= 500 {
        return Ok(Envelope::Invalid(format!(
            "连续签到{what}服务暂时不可用（HTTP {}）",
            reply.status
        )));
    }
    if !reply.body.is_object() {
        return Ok(Envelope::Invalid(format!(
            "连续签到{what}返回格式无法解析（HTTP {}）",
            reply.status
        )));
    }
    let Some(code) = biz else {
        return Ok(Envelope::Invalid(format!(
            "连续签到{what}缺少业务状态码（HTTP {}）",
            reply.status
        )));
    };
    if code == 0 {
        return Ok(Envelope::Ok(reply.body["data"].clone()));
    }
    Ok(Envelope::Refused(code, errors::raw_detail(&reply.body)))
}

fn map_refusal(code: i64, detail: &str, what: &str) -> CardPart {
    match code {
        CODE_NOT_ELIGIBLE => CardPart::Ineligible {
            message: if detail.is_empty() {
                "连续签到不可领".into()
            } else {
                format!("连续签到不可领（{detail}）")
            },
        },
        CODE_PROCESSING => CardPart::Pending {
            message: "连续签到奖励发放中，稍后再查".into(),
        },
        CODE_IDENTITY_UNAVAILABLE => CardPart::Failed {
            message: if detail.is_empty() {
                "连续签到身份暂不可用，稍后再试".into()
            } else {
                format!("连续签到身份暂不可用（{detail}）")
            },
        },
        CODE_ALREADY_CLAIMED => CardPart::Done {
            credit: None,
            streak: None,
        },
        _ => CardPart::Failed {
            message: if detail.is_empty() {
                format!("连续签到{what}失败（业务码 {code}）")
            } else {
                format!("连续签到{what}失败：{detail}（{code}）")
            },
        },
    }
}

fn parse_card(reply: &client::Reply, today: &str) -> Result<CardRead> {
    match inspect_reply(reply, "卡片读取")? {
        Envelope::Ok(data) => {
            if !data.is_object() {
                return Ok(CardRead::Failed("连续签到卡片缺少有效数据".into()));
            }
            let biz_date = util::text(&data, &["biz_date"]);
            if biz_date.is_empty() {
                return Ok(CardRead::Failed("连续签到卡片缺少业务日期".into()));
            }
            if valid_iso_day(&biz_date) && biz_date.as_str() < today {
                return Ok(CardRead::DayNotTurned(biz_date));
            }
            if data["card_visible"] != true {
                return Ok(CardRead::Hidden);
            }
            let status = util::text(&data, &["claim_status"]).to_ascii_lowercase();
            let streak = streak_days(&data["daily"]["streak"]);
            let projected_streak = projected_streak_days(&data["daily"]["streak"]);
            match status.as_str() {
                "claimed" => Ok(CardRead::Claimed {
                    credit: positive_points(&data["claimed_amount"]),
                    streak,
                }),
                "processing" => Ok(CardRead::Processing),
                _ => Ok(CardRead::Unclaimed {
                    biz_date,
                    streak,
                    projected_streak,
                }),
            }
        }
        Envelope::Refused(code, detail) => Ok(match map_refusal(code, &detail, "卡片读取") {
            CardPart::Done { credit, streak } => CardRead::Claimed { credit, streak },
            CardPart::Ineligible { message } => CardRead::Ineligible(message),
            CardPart::Pending { .. } => CardRead::Processing,
            CardPart::Failed { message } => CardRead::Failed(message),
            _ => CardRead::Failed("连续签到卡片读取异常".into()),
        }),
        Envelope::Invalid(message) => Ok(CardRead::Failed(message)),
    }
}

fn fetch_card(token: &str, today: &str) -> Result<CardRead> {
    match client::card_request("GET", CARD_PATH, token, None, "连续签到卡片读取") {
        Ok(reply) => parse_card(&reply, today),
        Err(error) if is_fatal_error(&error) => Err(error),
        Err(error) => Ok(CardRead::Failed(format!(
            "连续签到卡片无响应（{}）",
            error.message
        ))),
    }
}

fn ensure_same(snapshot: &account::Snapshot) -> Result<()> {
    if !account::same(snapshot, &account::read()?) {
        return Err(Error::http(409, "AutoClaw 账号已变化，已中止连续签到"));
    }
    Ok(())
}

pub fn run<F>(
    snapshot: &account::Snapshot,
    today: &str,
    ledger: &mut Value,
    save_ledger: &mut F,
) -> Result<CardPart>
where
    F: FnMut(&Value) -> Result<()>,
{
    let token = account::access(&snapshot.secret);
    let (biz_date, streak_before, projected_streak) = match fetch_card(&token, today)? {
        CardRead::Hidden => return Ok(CardPart::Inactive),
        CardRead::DayNotTurned(biz_date) => return Ok(CardPart::DayNotTurned { biz_date }),
        CardRead::Claimed { credit, streak } => return Ok(CardPart::Done { credit, streak }),
        CardRead::Processing => {
            return Ok(CardPart::Pending {
                message: "连续签到奖励发放中，稍后再查".into(),
            })
        }
        CardRead::Ineligible(message) => return Ok(CardPart::Ineligible { message }),
        CardRead::Failed(message) => return Ok(CardPart::Failed { message }),
        CardRead::Unclaimed {
            biz_date,
            streak,
            projected_streak,
        } => (biz_date, streak, projected_streak),
    };

    ensure_same(snapshot)?;
    let existing_key = (ledger["card"]["bizDate"] == biz_date)
        .then(|| util::text(&ledger["card"], &["requestId"]))
        .filter(|id| !id.is_empty());
    let request_id = match existing_key {
        Some(key) => key,
        None => util::uuid()?,
    };
    ledger["card"] = json!({
        "bizDate": biz_date,
        "requestId": request_id,
        "phase": "submitting",
        "at": sdk::now(),
    });
    save_ledger(ledger)?;
    ensure_same(snapshot)?;

    let body = json!({ "client_request_id": request_id });
    let reply = match client::card_request("POST", CLAIM_PATH, &token, Some(&body), "连续签到领取") {
        Ok(reply) => Some(reply),
        Err(error) if is_fatal_error(&error) => return Err(error),
        Err(_) => None,
    };
    ensure_same(snapshot)?;

    let Some(reply) = reply else {
        return reconcile_after_uncertain(&token, today, streak_before, ledger, save_ledger, "连续签到领取无响应");
    };

    match inspect_reply(&reply, "领取")? {
        Envelope::Ok(data) => {
            if !data.is_object() {
                return reconcile_after_uncertain(
                    &token,
                    today,
                    streak_before,
                    ledger,
                    save_ledger,
                    "连续签到领取结果格式无效",
                );
            }
            let result = util::text(&data, &["result"]);
            let amount = positive_points(&data["claimed_amount"]);
            let streak = streak_days(&data["streak"])
                .or(projected_streak)
                .or(streak_before);
            if result == "partial_success" {
                let msg = match amount {
                    Some(points) => format!("连续签到部分到账 +{points}，其余稍后重试"),
                    None => "连续签到部分到账，其余稍后重试".into(),
                };
                return Ok(CardPart::Failed { message: msg });
            }
            if result != "success" {
                return Ok(CardPart::Failed {
                    message: format!(
                        "连续签到领取未成功（{}）",
                        if result.is_empty() { "无结果" } else { &result }
                    ),
                });
            }
            let items = data["items"].as_array();
            let all_replayed = items
                .is_some_and(|list| !list.is_empty() && list.iter().all(|x| x["replayed"] == true));
            verify_after_claim(
                snapshot,
                &token,
                today,
                amount,
                streak,
                all_replayed,
                ledger,
                save_ledger,
            )
        }
        Envelope::Refused(CODE_ALREADY_CLAIMED, _) => {
            let (credit, streak) = match fetch_card(&token, today)? {
                CardRead::Claimed { credit, streak } => (credit, streak.or(streak_before)),
                _ => (None, streak_before),
            };
            ledger["card"]["phase"] = json!("done");
            let _ = save_ledger(ledger);
            Ok(CardPart::Done { credit, streak })
        }
        Envelope::Refused(CODE_NOT_ELIGIBLE, detail) => {
            ledger["card"] = Value::Null;
            let _ = save_ledger(ledger);
            Ok(map_refusal(CODE_NOT_ELIGIBLE, &detail, "领取"))
        }
        Envelope::Refused(CODE_PROCESSING, _) => Ok(CardPart::Pending {
            message: "连续签到奖励发放中，稍后再查".into(),
        }),
        Envelope::Refused(code, detail) => {
            let fallback = map_refusal(code, &detail, "领取");
            match fetch_card(&token, today)? {
                CardRead::Claimed { credit, streak } => {
                    ledger["card"]["phase"] = json!("claimed");
                    let _ = save_ledger(ledger);
                    Ok(CardPart::Claimed {
                        credit,
                        streak: streak.or(streak_before),
                        server_verified: true,
                    })
                }
                CardRead::Processing => Ok(CardPart::Pending {
                    message: "连续签到奖励发放中，稍后再查".into(),
                }),
                _ => Ok(fallback),
            }
        }
        Envelope::Invalid(message) => {
            reconcile_after_uncertain(&token, today, streak_before, ledger, save_ledger, &message)
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn verify_after_claim<F>(
    snapshot: &account::Snapshot,
    token: &str,
    today: &str,
    amount: Option<i64>,
    streak: Option<u32>,
    all_replayed: bool,
    ledger: &mut Value,
    save_ledger: &mut F,
) -> Result<CardPart>
where
    F: FnMut(&Value) -> Result<()>,
{
    let mut after = fetch_card(token, today)?;
    if matches!(after, CardRead::Unclaimed { .. }) {
        sdk::sleep(800)?;
        ensure_same(snapshot)?;
        after = fetch_card(token, today)?;
    }
    match after {
        CardRead::Claimed {
            credit: after_credit,
            streak: after_streak,
        } => {
            ledger["card"]["phase"] = json!("claimed");
            let _ = save_ledger(ledger);
            let final_credit = after_credit.or(amount);
            let final_streak = after_streak.or(streak);
            if all_replayed {
                Ok(CardPart::Done {
                    credit: final_credit,
                    streak: final_streak,
                })
            } else {
                Ok(CardPart::Claimed {
                    credit: final_credit,
                    streak: final_streak,
                    server_verified: true,
                })
            }
        }
        CardRead::Processing => Ok(CardPart::Pending {
            message: "连续签到已提交，奖励发放中，稍后再查".into(),
        }),
        CardRead::Unclaimed { .. } => Ok(CardPart::Failed {
            message: "连续签到提交后复核卡片仍为未领取，请稍后重试".into(),
        }),
        CardRead::Hidden | CardRead::DayNotTurned(_) | CardRead::Ineligible(_) | CardRead::Failed(_) => {
            if all_replayed {
                Ok(CardPart::Done {
                    credit: amount,
                    streak,
                })
            } else {
                Ok(CardPart::Claimed {
                    credit: amount,
                    streak,
                    server_verified: false,
                })
            }
        }
    }
}

fn reconcile_after_uncertain<F>(
    token: &str,
    today: &str,
    streak_before: Option<u32>,
    ledger: &mut Value,
    save_ledger: &mut F,
    reason: &str,
) -> Result<CardPart>
where
    F: FnMut(&Value) -> Result<()>,
{
    match fetch_card(token, today)? {
        CardRead::Claimed { credit, streak } => {
            ledger["card"]["phase"] = json!("claimed");
            let _ = save_ledger(ledger);
            Ok(CardPart::Claimed {
                credit,
                streak: streak.or(streak_before),
                server_verified: true,
            })
        }
        CardRead::Processing => Ok(CardPart::Pending {
            message: "连续签到奖励发放中，稍后再查".into(),
        }),
        _ => Ok(CardPart::Failed {
            message: format!("{reason}，请稍后重试"),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reply(status: u16, body: Value) -> client::Reply {
        client::Reply { status, body }
    }

    #[test]
    fn detects_hidden_day_not_turned_and_claimed_card() {
        let hidden = parse_card(
            &reply(
                200,
                json!({ "code": 0, "data": { "card_visible": false, "biz_date": "2026-12-01" } }),
            ),
            "2026-12-01",
        )
        .unwrap();
        assert!(matches!(hidden, CardRead::Hidden));

        let yesterday = parse_card(
            &reply(
                200,
                json!({ "code": 0, "data": { "card_visible": true, "biz_date": "2026-11-30", "claim_status": "claimed" } }),
            ),
            "2026-12-01",
        )
        .unwrap();
        assert!(matches!(yesterday, CardRead::DayNotTurned(d) if d == "2026-11-30"));

        let claimed = parse_card(
            &reply(
                200,
                json!({ "code": 0, "data": { "card_visible": true, "biz_date": "2026-12-01", "claim_status": "claimed", "claimed_amount": 300, "daily": { "streak": { "current_streak_days": 3 } } } }),
            ),
            "2026-12-01",
        )
        .unwrap();
        assert!(matches!(
            claimed,
            CardRead::Claimed {
                credit: Some(300),
                streak: Some(3)
            }
        ));
    }

    #[test]
    fn propagates_auth_and_ban_errors() {
        let auth = parse_card(
            &reply(200, json!({ "code": 410000, "msg": "用户未登录" })),
            "2026-12-01",
        );
        assert!(auth.is_err());
        assert_eq!(auth.err().unwrap().status, Some(401));

        let banned = parse_card(
            &reply(200, json!({ "code": 410004, "msg": "banned" })),
            "2026-12-01",
        );
        assert!(banned.is_err());
        assert_eq!(banned.err().unwrap().status, Some(403));
    }

    #[test]
    fn maps_refusal_codes_honestly() {
        assert!(matches!(
            map_refusal(650_301, "未命中活动", "领取"),
            CardPart::Ineligible { .. }
        ));
        assert!(matches!(
            map_refusal(650_302, "", "领取"),
            CardPart::Pending { .. }
        ));
        assert!(matches!(
            map_refusal(650_304, "", "领取"),
            CardPart::Done { .. }
        ));
    }
}
