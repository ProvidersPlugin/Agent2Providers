//! 原生 status→claim→同设备 status 回查，空体 {}；明确 9074 时换新 16 位设备号小步重试（同轮内仍固定设备号），
//! 1001 最多续期后重试一次；瞬时失败仅短时冷却不锁至次日，仅已确认签到、活动未开放或领取后回查未确认才暂停至次日。
//! 没有新手领取端点证据，不能把查询或登录冒充领取。

use super::{account, client, credentials, device, endpoints, errors, headers, refresh, util};
use agent2api_wasm_sdk::{self as sdk, json, state::Scope, AccountLock, Error, Result, Value};

const KEY: &str = "daily-checkin";
/// 进行中占位与瞬时失败短时冷却（3 分钟）：覆盖单次 RPC 超时（120s）并阻挡立即重复触发，
/// 同时低于宿主默认（10 分钟）及常见（5 分钟）补签间隔，避免锁死当天后续自动补签轮次。
const IN_FLIGHT_GUARD_MS: i64 = 3 * 60_000;
const TRANSIENT_COOLDOWN_MS: i64 = 3 * 60_000;
/// 明确 9074 软拒绝时同轮换新设备号的小步重试间隔（最多额外重试 2 次，总等待 4s）。
const RETRY_9074_DELAYS_MS: [u64; 2] = [1_500, 2_500];

#[derive(Debug, PartialEq)]
enum RunOutcome {
    Claimed { credit: Option<f64> },
    Done { credit: Option<f64> },
    Inactive,
    Unconfirmed { message: &'static str },
}

fn account_binding(secret: &Value) -> String {
    util::digest(
        json!([
            credentials::variant(secret),
            secret["uid"],
            secret["deviceId"],
            secret["machineId"]
        ])
        .to_string()
        .as_bytes(),
    )
}

fn tomorrow(now: i64) -> i64 {
    (now.saturating_add(8 * 3600_000).div_euclid(86_400_000) + 1) * 86_400_000 - 8 * 3600_000
}

fn short_until(now: i64, duration_ms: i64) -> i64 {
    now.saturating_add(duration_ms).min(tomorrow(now))
}

fn report(outcome: &str, message: &str, credit: Option<f64>, retry: Option<i64>) -> Value {
    json!({ "outcome": outcome, "message": message, "credit": credit.map(|n| n.to_string()), "streak": null, "retryAt": retry })
}

fn is_9074(error: &Error) -> bool {
    error.upstream_code == Some(9074)
}

fn guard_reply(state: &Value, binding: &str, now: i64, manual: bool) -> Option<Value> {
    if manual || state["binding"] != binding {
        return None;
    }
    let retry_at = state["retryAt"].as_i64().filter(|at| *at > now)?;
    if state["completed"] == true {
        return Some(report(
            "done",
            "Trae 今日已有确认过的签到记录",
            None,
            Some(retry_at),
        ));
    }
    if state["outcome"] == "inactive" {
        return Some(report(
            "inactive",
            "Trae 当前未开放每日签到活动",
            None,
            Some(retry_at),
        ));
    }
    if state["pause"] == "cooldown" {
        return Some(report(
            "failed",
            "Trae 签到处于短时冷却中，稍后自动轮次将继续重试，也可手动重新发起",
            None,
            Some(retry_at),
        ));
    }
    Some(report(
        "failed",
        "Trae 本日签到已暂停自动重试，可手动重新发起",
        None,
        Some(retry_at),
    ))
}

fn roundtrip(secret: &Value, endpoint: &str, device: &str) -> Result<Value> {
    for bearer in [false, true] {
        let reply = client::post(
            &format!("{}{endpoint}", endpoints::ACCOUNT),
            headers::ug(secret, device, bearer)?,
            &json!({}),
        )?;
        if !(200..300).contains(&reply.status) {
            return Err(errors::upstream(reply.status, &reply.body));
        }
        if !reply.body.is_object() {
            return Err(Error::http(502, "Trae 签到返回格式无效"));
        }
        let code = errors::code(&reply.body)
            .ok_or_else(|| Error::http(502, "Trae 签到返回缺少明确业务状态"))?;
        if code == 0 && !errors::failed(&reply.body) {
            return Ok(reply.body);
        }
        let error = errors::upstream(reply.status, &reply.body);
        // 状态查询可在明确非鉴权、非限流业务拒绝后试另一种已知头；领奖只能提交一次。
        if endpoint == endpoints::CHECKIN_CLAIM
            || matches!(code, 9074 | 4011 | 1001 | 401 | 20101 | 20401 | 20405)
            || bearer
        {
            return Err(error);
        }
    }
    Err(Error::http(502, "Trae 签到未得到可接受的回应"))
}

fn done(value: &Value) -> bool {
    value["checked_in"] == true || value["did_checked_in"] == true
}
fn credit(value: &Value) -> Option<f64> {
    util::number(&value["credits"])
        .filter(|v| *v > 0.0)
        .or_else(|| util::number(&value["extra_credits"]).filter(|v| *v > 0.0))
}

fn run(record: &Value, device: &str) -> Result<RunOutcome> {
    account::unchanged(&record["secret"])?;
    let secret = credentials::parse(&record["secret"])?;
    let before = roundtrip(&secret, endpoints::CHECKIN_STATUS, device)?;
    // 缺enable不是已确认没活动，缺签到状态不是已确认未签到。
    let enabled = before["enable"]
        .as_bool()
        .ok_or_else(|| Error::http(502, "Trae 签到状态缺少活动开关"))?;
    if !enabled {
        return Ok(RunOutcome::Inactive);
    }
    if done(&before) {
        return Ok(RunOutcome::Done {
            credit: credit(&before),
        });
    }
    if before["checked_in"].as_bool().is_none() && before["did_checked_in"].as_bool().is_none() {
        return Err(Error::http(502, "Trae 签到状态不完整，未尝试领取"));
    }
    account::unchanged(&record["secret"])?;
    let claim = roundtrip(&secret, endpoints::CHECKIN_CLAIM, device)?;
    let after = match roundtrip(&secret, endpoints::CHECKIN_STATUS, device) {
        Ok(after) => after,
        Err(_) => {
            return Ok(RunOutcome::Unconfirmed {
                message: "Trae 领取后回查未完成，不能确认奖励到账；本日暂停自动重试",
            });
        }
    };
    account::unchanged(&record["secret"])?;
    if !done(&after) {
        return Ok(RunOutcome::Unconfirmed {
            message: "Trae 领取返回成功但同设备回查未确认，本日暂停自动重试",
        });
    }
    Ok(RunOutcome::Claimed {
        credit: credit(&claim).or_else(|| credit(&after)),
    })
}

fn execute_with_retries<FRun, FDev, FSleep, FRefresh>(
    record: &mut Value,
    mut run_once: FRun,
    mut next_device: FDev,
    mut sleep: FSleep,
    mut refresh_record: FRefresh,
) -> Result<RunOutcome>
where
    FRun: FnMut(&Value, &str) -> Result<RunOutcome>,
    FDev: FnMut() -> Result<String>,
    FSleep: FnMut(u64) -> Result<()>,
    FRefresh: FnMut(&Value) -> Result<Option<Value>>,
{
    let mut refreshed = false;
    let mut retries_9074 = 0usize;
    loop {
        let device = next_device()?;
        match run_once(record, &device) {
            Ok(outcome) => return Ok(outcome),
            Err(error) if error.code.as_deref() == Some("trae_session_expired") && !refreshed => {
                match refresh_record(record)? {
                    Some(updated) => {
                        *record = updated;
                        refreshed = true;
                    }
                    None => return Err(error),
                }
            }
            Err(error) if is_9074(&error) && retries_9074 < RETRY_9074_DELAYS_MS.len() => {
                let delay = RETRY_9074_DELAYS_MS[retries_9074];
                retries_9074 += 1;
                sleep(delay)?;
            }
            Err(error) => return Err(error),
        }
    }
}

fn finalize(binding: String, now: i64, result: Result<RunOutcome>) -> Result<(Value, Value)> {
    let until = tomorrow(now);
    match result {
        Ok(RunOutcome::Claimed { credit }) => {
            let message = if credit.is_some() {
                "Trae 每日奖励已由回查确认"
            } else {
                "Trae 签到已确认，上游未给出奖励数额"
            };
            Ok((
                report("claimed", message, credit, Some(until)),
                json!({
                    "binding": binding,
                    "retryAt": until,
                    "completed": true,
                    "outcome": "claimed",
                }),
            ))
        }
        Ok(RunOutcome::Done { credit }) => Ok((
            report("done", "Trae 今日已经签到", credit, Some(until)),
            json!({
                "binding": binding,
                "retryAt": until,
                "completed": true,
                "outcome": "done",
            }),
        )),
        Ok(RunOutcome::Inactive) => Ok((
            report("inactive", "Trae 当前未开放每日签到活动", None, Some(until)),
            json!({
                "binding": binding,
                "retryAt": until,
                "completed": false,
                "outcome": "inactive",
            }),
        )),
        Ok(RunOutcome::Unconfirmed { message }) => Ok((
            report("failed", message, None, Some(until)),
            json!({
                "binding": binding,
                "retryAt": until,
                "completed": false,
                "pause": "daily",
            }),
        )),
        Err(error) if error.code.as_deref() == Some("trae_session_expired") => Err(error),
        Err(error) => {
            let cooldown = short_until(now, TRANSIENT_COOLDOWN_MS);
            let mut body = report("failed", &error.message, None, Some(cooldown));
            if let Some(code) = error.upstream_code {
                body["details"] = json!({ "code": code });
            }
            Ok((
                body,
                json!({
                    "binding": binding,
                    "retryAt": cooldown,
                    "completed": false,
                    "pause": "cooldown",
                }),
            ))
        }
    }
}

pub fn claim(params: &Value) -> Result<Value> {
    let _lock = AccountLock::acquire()?;
    let mut record = refresh::locked(account::current()?, false)?;
    let secret = credentials::parse(&record["secret"])?;
    let now = util::now()?;
    let old = sdk::state::get(Scope::Account, KEY, 1)?;
    if !old.compatible {
        return Err(Error::http(409, "Trae 签到状态版本不兼容"));
    }
    let binding = account_binding(&secret);
    if let Some(guarded) = guard_reply(&old.value, &binding, now, params["manual"] == true) {
        return Ok(guarded);
    }
    // 先登记短时进行中占位，异常退出或超时不会锁死到次日，也防止立即重复触发。
    let in_flight_until = short_until(now, IN_FLIGHT_GUARD_MS);
    if !sdk::state::compare_exchange(
        Scope::Account,
        KEY,
        1,
        old.revision,
        json!({
            "binding": binding,
            "retryAt": in_flight_until,
            "completed": false,
            "pause": "cooldown",
        }),
        0,
    )? {
        return Err(Error::http(409, "Trae 另一轮签到正在处理"));
    }
    let reservation = sdk::state::get(Scope::Account, KEY, 1)?;
    let primary_device = device::ug_device_id(&secret);
    let mut used_primary = false;
    let result = execute_with_retries(
        &mut record,
        run,
        || {
            if !used_primary && device::is_15_digits(&primary_device) {
                used_primary = true;
                return Ok(primary_device.clone());
            }
            util::digits(15)
        },
        sdk::sleep,
        |current| {
            if util::text(&credentials::parse(&current["secret"])?, &["refreshToken"]).is_empty() {
                return Ok(None);
            }
            Ok(Some(refresh::locked(account::current()?, true)?))
        },
    );
    let done_at = util::now()?;
    let binding = account_binding(&credentials::parse(&record["secret"])?);
    let (report, next_state) = finalize(binding, done_at, result)?;
    account::unchanged(&record["secret"])?;
    if !sdk::state::compare_exchange(
        Scope::Account,
        KEY,
        1,
        reservation.revision,
        next_state,
        0,
    )? {
        return Err(Error::http(409, "Trae 签到记录已变化，未覆盖现有结果"));
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn beijing_ms(hour: i64, minute: i64) -> i64 {
        // 2026-11-27 00:00:00 UTC+8 = 2026-11-26 16:00:00 UTC
        let base_utc = 1_795_622_400_000_i64;
        base_utc + hour * 3_600_000 + minute * 60_000
    }

    #[test]
    fn retries_9074_with_fresh_devices_and_succeeds() {
        let mut record = json!({ "secret": { "accessToken": "tok" } });
        let mut devices = Vec::new();
        let mut sleeps = Vec::new();
        let mut seq = 0u32;

        let outcome = execute_with_retries(
            &mut record,
            |_, dev| {
                devices.push(dev.to_string());
                if devices.len() < 3 {
                    Err(errors::upstream(200, &json!({ "code": 9074 })))
                } else {
                    Ok(RunOutcome::Claimed {
                        credit: Some(100.0),
                    })
                }
            },
            || {
                seq += 1;
                Ok(format!("{seq:016}"))
            },
            |ms| {
                sleeps.push(ms);
                Ok(())
            },
            |_| Ok(None),
        )
        .expect("should succeed on third attempt");

        assert_eq!(
            outcome,
            RunOutcome::Claimed {
                credit: Some(100.0)
            }
        );
        assert_eq!(
            devices,
            vec!["0000000000000001", "0000000000000002", "0000000000000003"]
        );
        assert_eq!(sleeps, vec![1_500, 2_500]);
    }

    #[test]
    fn bounds_9074_retries_and_does_not_lock_until_tomorrow() {
        let now = beijing_ms(1, 10);
        let mut record = json!({ "secret": { "accessToken": "tok" } });
        let mut attempts = 0usize;
        let mut sleeps = Vec::new();

        let result = execute_with_retries(
            &mut record,
            |_, _| {
                attempts += 1;
                Err(errors::upstream(200, &json!({ "code": 9074 })))
            },
            || Ok("1234567890123456".into()),
            |ms| {
                sleeps.push(ms);
                Ok(())
            },
            |_| Ok(None),
        );

        assert_eq!(attempts, 1 + RETRY_9074_DELAYS_MS.len());
        assert_eq!(sleeps, RETRY_9074_DELAYS_MS);

        let (body, state) = finalize("bind-1".into(), now, result).expect("transient report");
        assert_eq!(body["outcome"], json!("failed"));
        assert_eq!(body["details"]["code"], json!(9074));
        assert!(body["message"].as_str().unwrap().contains("9074"));
        let expected_cooldown = now + TRANSIENT_COOLDOWN_MS;
        assert_eq!(body["retryAt"], json!(expected_cooldown));
        assert!(expected_cooldown < tomorrow(now));
        assert_eq!(state["completed"], json!(false));
        assert_eq!(state["pause"], json!("cooldown"));
        assert_eq!(state["retryAt"], json!(expected_cooldown));

        // 冷却期内自动触发被短时挡回，手动仍可发起。
        let during = guard_reply(&state, "bind-1", now + 60_000, false)
            .expect("cooldown blocks immediate duplicate");
        assert_eq!(during["outcome"], json!("failed"));
        assert!(during["message"].as_str().unwrap().contains("短时冷却"));
        assert!(guard_reply(&state, "bind-1", now + 60_000, true).is_none());

        // 5 分钟或 10 分钟后的自动补签轮次不被挡回。
        assert!(guard_reply(&state, "bind-1", now + 5 * 60_000, false).is_none());
        assert!(guard_reply(&state, "bind-1", now + 10 * 60_000, false).is_none());
    }

    #[test]
    fn non_9074_transient_errors_do_not_retry_same_round_or_lock_tomorrow() {
        let now = beijing_ms(0, 9);
        let cases = [
            errors::upstream(200, &json!({ "code": 4011 })),
            errors::upstream(429, &Value::Null),
            errors::upstream(503, &Value::Null),
            errors::transport(Error::coded("timeout", "timeout")),
            errors::transport(Error::new("connection reset")),
        ];
        for err in cases {
            let mut record = json!({ "secret": { "accessToken": "tok" } });
            let mut attempts = 0usize;
            let mut slept = false;
            let result = execute_with_retries(
                &mut record,
                |_, _| {
                    attempts += 1;
                    Err(err.clone())
                },
                || Ok("1234567890123456".into()),
                |_| {
                    slept = true;
                    Ok(())
                },
                |_| Ok(None),
            );
            assert_eq!(attempts, 1);
            assert!(!slept);
            let (body, state) = finalize("bind-2".into(), now, result).expect("report");
            assert_eq!(body["outcome"], json!("failed"));
            assert_eq!(state["pause"], json!("cooldown"));
            assert_eq!(state["retryAt"], json!(now + TRANSIENT_COOLDOWN_MS));
            assert!(guard_reply(&state, "bind-2", now + 10 * 60_000, false).is_none());
        }
    }

    #[test]
    fn completed_inactive_and_unconfirmed_pause_until_tomorrow() {
        let now = beijing_ms(0, 5);
        let until = tomorrow(now);

        let (claimed_body, claimed_state) = finalize(
            "bind-3".into(),
            now,
            Ok(RunOutcome::Claimed { credit: Some(50.0) }),
        )
        .unwrap();
        assert_eq!(claimed_body["outcome"], json!("claimed"));
        assert_eq!(claimed_body["retryAt"], json!(until));
        assert_eq!(claimed_state["completed"], json!(true));
        let guarded_done = guard_reply(&claimed_state, "bind-3", now + 3_600_000, false).unwrap();
        assert_eq!(guarded_done["outcome"], json!("done"));

        let (_, inactive_state) =
            finalize("bind-3".into(), now, Ok(RunOutcome::Inactive)).unwrap();
        let guarded_inactive =
            guard_reply(&inactive_state, "bind-3", now + 3_600_000, false).unwrap();
        assert_eq!(guarded_inactive["outcome"], json!("inactive"));

        let (_, unconfirmed_state) = finalize(
            "bind-3".into(),
            now,
            Ok(RunOutcome::Unconfirmed {
                message: "Trae 领取后回查未完成，不能确认奖励到账；本日暂停自动重试",
            }),
        )
        .unwrap();
        assert_eq!(unconfirmed_state["pause"], json!("daily"));
        assert_eq!(unconfirmed_state["retryAt"], json!(until));
        let guarded_daily =
            guard_reply(&unconfirmed_state, "bind-3", now + 3_600_000, false).unwrap();
        assert_eq!(guarded_daily["outcome"], json!("failed"));
        assert!(guarded_daily["message"]
            .as_str()
            .unwrap()
            .contains("本日签到已暂停自动重试"));
        assert!(guard_reply(&unconfirmed_state, "bind-3", now + 3_600_000, true).is_none());
    }

    #[test]
    fn session_expired_refreshes_once_and_late_night_cooldown_caps_at_tomorrow() {
        let mut record = json!({ "secret": { "accessToken": "old", "refreshToken": "rt" } });
        let mut refreshes = 0usize;
        let mut attempts = 0usize;
        let outcome = execute_with_retries(
            &mut record,
            |rec, _| {
                attempts += 1;
                if rec["secret"]["accessToken"] == "old" {
                    Err(errors::expired())
                } else {
                    Ok(RunOutcome::Done { credit: None })
                }
            },
            || Ok("1234567890123456".into()),
            |_| Ok(()),
            |_| {
                refreshes += 1;
                Ok(Some(json!({ "secret": { "accessToken": "new", "refreshToken": "rt" } })))
            },
        )
        .unwrap();
        assert_eq!(outcome, RunOutcome::Done { credit: None });
        assert_eq!(refreshes, 1);
        assert_eq!(attempts, 2);

        // 23:59 触发短冷却不得跨过次日零点。
        let late = beijing_ms(23, 59);
        assert_eq!(short_until(late, TRANSIENT_COOLDOWN_MS), tomorrow(late));
    }
}
