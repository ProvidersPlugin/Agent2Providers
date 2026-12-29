//! AutoClaw 国际版签到：2.6 连续签到卡片 + 旧版 daily_signin 双链路并行领取，
//! 领取后回查官方状态并核对钱包余额与积分收入流水，避免未到账被误报成功或凌晨误锁整天。
use super::{
    account,
    checkin_card::{self, CardPart},
    checkin_observe::{
        check_watch_gain, observe_credit_arrival, read_balance, read_income_snapshot,
        CreditObservation, IncomeSnapshot,
    },
    client, endpoints, promotion, refresh, util,
};
use agent2api_wasm_sdk::{self as sdk, json, AccountLock, Error, Result, Value};

const KIND: &str = "autoclawDailySignin";
const TASK_COMPLETE: &str = "/autoclaw-proxy/proxy/autoclaw-task-complete";
const TASK_LIST: &str = "/autoclaw-proxy/proxy/autoclaw-task-list";
const RETRY_DELAY_MS: i64 = 600_000;
const WATCH_TIMEOUT_MS: i64 = 1_800_000;

#[derive(Clone, Debug, PartialEq, Eq)]
enum TaskPart {
    Claimed {
        credit: Option<i64>,
        streak: Option<u32>,
        server_verified: bool,
    },
    Done {
        credit: Option<i64>,
        streak: Option<u32>,
    },
    Inactive,
    Pending {
        message: String,
    },
    Failed {
        message: String,
    },
}

impl TaskPart {
    fn is_claimed(&self) -> bool {
        matches!(self, Self::Claimed { .. })
    }

    fn credit(&self) -> Option<i64> {
        match self {
            Self::Claimed { credit, .. } | Self::Done { credit, .. } => *credit,
            _ => None,
        }
    }

    fn streak(&self) -> Option<u32> {
        match self {
            Self::Claimed { streak, .. } | Self::Done { streak, .. } => *streak,
            _ => None,
        }
    }

    fn summary(&self) -> Option<String> {
        match self {
            Self::Claimed { credit, streak, .. } => {
                let mut text = match credit {
                    Some(points) if *points > 0 => format!("每日签到 +{points}"),
                    _ => "每日签到已领取".to_string(),
                };
                if let Some(days) = streak.filter(|days| *days > 0) {
                    text.push_str(&format!(" · 连续 {days} 天"));
                }
                Some(text)
            }
            Self::Done { credit, .. } => Some(match credit {
                Some(points) if *points > 0 => format!("每日签到已领（+{points}）"),
                _ => "每日签到今日已领".to_string(),
            }),
            Self::Inactive => None,
            Self::Pending { message } | Self::Failed { message } => Some(message.clone()),
        }
    }

    fn to_detail(&self) -> Value {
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
            Self::Inactive => json!({ "outcome": "inactive" }),
            Self::Pending { message } => json!({ "outcome": "pending", "msg": message }),
            Self::Failed { message } => json!({ "outcome": "failed", "msg": message }),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct MergedReport {
    outcome: &'static str,
    credit: Option<i64>,
    streak: Option<u32>,
    message: String,
    retry_at: Option<i64>,
    verified: bool,
}

fn save(value: &Value) -> Result<()> {
    sdk::host("ledger.put", json!({ "kind": KIND, "value": value })).map(|_| ())
}

fn identity(snapshot: &account::Snapshot) -> String {
    let user = account::user(&snapshot.secret);
    util::hash(
        &json!([
            endpoints::PROVIDER,
            snapshot.record["id"],
            if user.is_empty() {
                util::hash(&account::access(&snapshot.secret))
            } else {
                user
            }
        ])
        .to_string(),
    )
}

fn is_auth_error(error: &Error) -> bool {
    error.status == Some(401) || error.upstream_code.is_some_and(client::auth_code)
}

fn is_fatal_error(error: &Error) -> bool {
    error.code.as_deref() == Some("forbidden")
        || is_auth_error(error)
        || error.upstream_code == Some(410_004)
}

fn is_endpoint_retired(error: &Error) -> bool {
    matches!(error.status, Some(404 | 410))
}

fn ensure_same(snapshot: &account::Snapshot, msg: &str) -> Result<()> {
    if !account::same(snapshot, &account::read()?) {
        return Err(Error::http(409, msg));
    }
    Ok(())
}

pub fn claim(params: &Value) -> Result<Value> {
    let manual = params["manual"] == true;
    let initial = account::read()?;
    let mut preserved_card: Option<CardPart> = None;
    let mut preserved_before: Option<(Option<f64>, Option<IncomeSnapshot>)> = None;
    match claim_attempt(manual, &mut preserved_card, &mut preserved_before) {
        Err(error)
            if is_auth_error(&error)
                && !initial.local
                && !account::refresh_token(&initial.secret).is_empty() =>
        {
            ensure_same(&initial, "AutoClaw 账号已变化，请重新发起签到")?;
            refresh::force()?;
            let fresh = account::read()?;
            if identity(&fresh) != identity(&initial) {
                return Err(Error::http(
                    409,
                    "AutoClaw 续期后账号身份不一致，已中止签到",
                ));
            }
            claim_attempt(manual, &mut preserved_card, &mut preserved_before)
        }
        other => other,
    }
}

fn claim_attempt(
    manual: bool,
    preserved_card: &mut Option<CardPart>,
    preserved_before: &mut Option<(Option<f64>, Option<IncomeSnapshot>)>,
) -> Result<Value> {
    let initial = account::read()?;
    let _lock = AccountLock::acquire()?;
    let current = account::read()?;
    if !account::same(&initial, &current) {
        return Err(Error::http(409, "AutoClaw 账号已变化，未执行签到"));
    }
    let day = util::day()?;
    let id = identity(&current);
    let mut ledger = sdk::host("ledger.get", json!({ "kind": KIND }))?;
    if !ledger.is_null() && !ledger.is_object() {
        return Err(Error::http(409, "AutoClaw 签到台账格式异常，未执行签到"));
    }
    if !ledger.is_object() || ledger["day"] != day || ledger["identity"] != id {
        ledger = json!({ "day": day, "identity": id, "completed": false, "verified": false });
    }
    let now = sdk::now();
    if !manual {
        if ledger["inFlightUntil"].as_i64().unwrap_or(0) > now {
            return Ok(build_output(
                &MergedReport {
                    outcome: "inactive",
                    credit: None,
                    streak: None,
                    message: "上一轮签到结果尚未确认，稍后会核对状态".into(),
                    retry_at: Some(ledger["inFlightUntil"].as_i64().unwrap_or(now + 60_000)),
                    verified: false,
                },
                json!({ "pending": true }),
            ));
        }
        if ledger["retryAt"].as_i64().unwrap_or(0) > now {
            return Ok(build_output(
                &MergedReport {
                    outcome: "inactive",
                    credit: None,
                    streak: None,
                    message: "本轮签到尚在冷却，稍后继续核对".into(),
                    retry_at: ledger["retryAt"].as_i64(),
                    verified: false,
                },
                json!({ "pending": true }),
            ));
        }
        if ledger["completed"] == true
            && ledger["verified"] == true
            && !ledger["creditWatch"].is_object()
        {
            let mut merged = MergedReport {
                outcome: "done",
                credit: None,
                streak: None,
                message: "今天已签到".into(),
                retry_at: None,
                verified: true,
            };
            let reward = run_promotion(&current, &mut ledger)?;
            attach_promotion(&mut merged, &reward);
            return Ok(build_output(
                &merged,
                json!({
                    "success": false,
                    "alreadyCompleted": true,
                    "cached": true,
                    "promotionReward": reward
                }),
            ));
        }
    }

    let (before_balance, before_income) = match preserved_before.clone() {
        Some(baseline) if preserved_card.as_ref().is_some_and(CardPart::is_claimed) => baseline,
        _ => {
            let balance = read_balance(&current.secret)?;
            let income = read_income_snapshot(&current.secret, &day)?;
            *preserved_before = Some((balance, income.clone()));
            (balance, income)
        }
    };
    ensure_same(&current, "AutoClaw 账号已变化，未执行签到")?;

    let mut save_checked = |value: &Value| -> Result<()> {
        ensure_same(&current, "AutoClaw 账号已变化，未写入签到台账")?;
        save(value)
    };

    let mut card = match preserved_card.clone() {
        Some(done_card) => done_card,
        None => {
            let result = checkin_card::run(&current, &day, &mut ledger, &mut save_checked)?;
            if matches!(
                result,
                CardPart::Claimed { .. }
                    | CardPart::Done { .. }
                    | CardPart::Ineligible { .. }
                    | CardPart::Inactive
            ) {
                *preserved_card = Some(result.clone());
            }
            result
        }
    };
    ensure_same(&current, "AutoClaw 账号已变化，已中止签到")?;

    let mut task = if matches!(card, CardPart::DayNotTurned { .. }) {
        TaskPart::Inactive
    } else {
        run_daily_task(&current, &mut ledger, &mut save_checked)?
    };
    ensure_same(&current, "AutoClaw 账号已变化，已中止签到")?;

    let mut credit_note: Option<String> = None;
    let mut observed_credit: Option<i64> = None;
    let mut delayed_state: Option<MergedReport> = None;

    if card.is_claimed() || task.is_claimed() {
        let observation =
            observe_credit_arrival(&current, &day, before_balance, before_income.as_ref())?;
        let expected_points = [
            card.is_claimed().then(|| card.credit()).flatten(),
            task.is_claimed().then(|| task.credit()).flatten(),
        ]
        .into_iter()
        .flatten()
        .fold(0_i64, i64::saturating_add);
        let card_verified = matches!(card, CardPart::Claimed { server_verified: true, .. });
        let task_verified = matches!(task, TaskPart::Claimed { server_verified: true, .. });
        let any_verified = card_verified || task_verified;
        let all_claimed_verified =
            (!card.is_claimed() || card_verified) && (!task.is_claimed() || task_verified);

        match observation {
            CreditObservation::Confirmed {
                observed_points, ..
            } => {
                ledger["creditWatch"] = Value::Null;
                observed_credit = Some(observed_points);
                credit_note = Some(format!("已核对积分到账 +{observed_points}"));
            }
            CreditObservation::NotObserved => {
                if expected_points <= 0 {
                    ledger["creditWatch"] = Value::Null;
                    let reason = "签到接口返回完成，但余额与积分流水均未见新增积分，请稍后重试";
                    if card.is_claimed() {
                        card = CardPart::Failed {
                            message: reason.into(),
                        };
                    }
                    if task.is_claimed() {
                        task = TaskPart::Failed {
                            message: reason.into(),
                        };
                    }
                } else if any_verified {
                    ledger["creditWatch"] = json!({
                        "day": day,
                        "at": sdk::now(),
                        "beforeBalance": before_balance,
                        "beforeCounts": before_income.as_ref().map(|s| &s.counts),
                        "expectedPoints": expected_points,
                    });
                    let reason =
                        "已提交签到且官方状态显示已完成，但余额与积分流水暂未见新增积分，稍后自动复核";
                    if card.is_claimed() {
                        card = CardPart::Pending {
                            message: reason.into(),
                        };
                    }
                    if task.is_claimed() {
                        task = TaskPart::Pending {
                            message: reason.into(),
                        };
                    }
                } else {
                    let reason = "签到提交后未在官方状态、余额及积分流水中确认到账，请稍后重试";
                    if card.is_claimed() {
                        card = CardPart::Failed {
                            message: reason.into(),
                        };
                    }
                    if task.is_claimed() {
                        task = TaskPart::Failed {
                            message: reason.into(),
                        };
                    }
                }
            }
            CreditObservation::Unavailable => {
                if all_claimed_verified && expected_points > 0 {
                    credit_note = Some("余额与流水复核暂不可用，请以官方余额为准".into());
                } else {
                    let reason = "签到结果待确认且暂无法核对余额与流水，稍后自动复核";
                    if card.is_claimed() {
                        card = CardPart::Pending {
                            message: reason.into(),
                        };
                    }
                    if task.is_claimed() {
                        task = TaskPart::Pending {
                            message: reason.into(),
                        };
                    }
                }
            }
        }
    } else if ledger["creditWatch"].is_object() && ledger["creditWatch"]["day"] == day {
        let gained = check_watch_gain(&ledger["creditWatch"], before_balance, before_income.as_ref());
        if let Some(points) = gained.filter(|points| *points > 0) {
            ledger["creditWatch"] = Value::Null;
            if !matches!(card, CardPart::Failed { .. } | CardPart::Pending { .. })
                && !matches!(task, TaskPart::Failed { .. } | TaskPart::Pending { .. })
            {
                delayed_state = Some(MergedReport {
                    outcome: "claimed",
                    credit: Some(points),
                    streak: card.streak().or_else(|| task.streak()),
                    message: format!("复核确认今日签到积分已到账 +{points}"),
                    retry_at: None,
                    verified: true,
                });
            }
        } else if !matches!(
            card,
            CardPart::Failed { .. } | CardPart::Pending { .. } | CardPart::DayNotTurned { .. }
        ) && !matches!(task, TaskPart::Failed { .. } | TaskPart::Pending { .. })
        {
            let watch_at = ledger["creditWatch"]["at"].as_i64().unwrap_or(0);
            if sdk::now().saturating_sub(watch_at) < WATCH_TIMEOUT_MS {
                delayed_state = Some(MergedReport {
                    outcome: "inactive",
                    credit: None,
                    streak: card.streak().or_else(|| task.streak()),
                    message: "官方状态显示已签，但余额与积分流水仍未见新增积分，稍后继续复核".into(),
                    retry_at: Some(sdk::now() + RETRY_DELAY_MS),
                    verified: false,
                });
            } else {
                ledger["creditWatch"] = Value::Null;
                delayed_state = Some(MergedReport {
                    outcome: "failed",
                    credit: None,
                    streak: card.streak().or_else(|| task.streak()),
                    message: "官方状态显示已签，但多次复核余额与积分流水均未见新增积分，请前往官方客户端核实".into(),
                    retry_at: None,
                    verified: false,
                });
            }
        }
    }

    let mut merged = delayed_state.unwrap_or_else(|| {
        merge_parts(
            &card,
            &task,
            observed_credit,
            credit_note.as_deref(),
            sdk::now(),
        )
    });

    ledger["completed"] = json!(matches!(merged.outcome, "claimed" | "done"));
    ledger["verified"] = json!(merged.verified);
    if matches!(merged.outcome, "claimed" | "done") || merged.retry_at.is_none() {
        ledger["inFlightUntil"] = json!(0);
    }
    ledger["retryAt"] = match merged.retry_at {
        Some(at) => json!(at),
        None => Value::Null,
    };
    ledger["updatedAt"] = json!(sdk::now());
    ensure_same(&current, "AutoClaw 账号已变化，未把旧签到结果写到新身份")?;
    save(&ledger)?;

    let reward = if matches!(card, CardPart::DayNotTurned { .. }) {
        Value::Null
    } else {
        run_promotion(&current, &mut ledger)?
    };
    ensure_same(&current, "AutoClaw 账号已变化，请重新查询签到与活动结果")?;
    attach_promotion(&mut merged, &reward);

    Ok(build_output(
        &merged,
        json!({
            "success": merged.outcome == "claimed",
            "alreadyCompleted": merged.outcome == "done",
            "rewardPoints": merged.credit,
            "observedPoints": observed_credit,
            "card": card.to_detail(),
            "task": task.to_detail(),
            "promotionReward": reward,
        }),
    ))
}

fn run_daily_task<F>(
    snapshot: &account::Snapshot,
    ledger: &mut Value,
    save_ledger: &mut F,
) -> Result<TaskPart>
where
    F: FnMut(&Value) -> Result<()>,
{
    let task_entry = match find_daily_task(&snapshot.secret) {
        Ok(entry) => entry,
        Err(error) if is_fatal_error(&error) => return Err(error),
        Err(error) if is_endpoint_retired(&error) => return Ok(TaskPart::Inactive),
        Err(error) => {
            return Ok(TaskPart::Failed {
                message: format!("每日签到任务列表查询失败（{}）", error.message),
            })
        }
    };
    let Some(task) = task_entry else {
        return Ok(TaskPart::Inactive);
    };
    let task_points = checkin_card::positive_points(&task["reward_points"]);
    if is_task_completed(&task) {
        ledger["inFlightUntil"] = json!(0);
        return Ok(TaskPart::Done {
            credit: task_points,
            streak: None,
        });
    }

    ensure_same(snapshot, "AutoClaw 账号已变化，未提交每日签到")?;
    ledger["inFlightUntil"] = json!(sdk::now() + 120_000);
    save_ledger(ledger)?;

    let body = json!({ "task_id": "daily_signin", "source_id": "autoclaw" });
    let posted = client::post(TASK_COMPLETE, &account::access(&snapshot.secret), &body, "签到")
        .and_then(|payload| {
            client::business(&payload, "签到")?;
            Ok(payload)
        });
    let payload = match posted {
        Ok(payload) => payload,
        Err(error) if is_fatal_error(&error) => return Err(error),
        Err(error) if is_endpoint_retired(&error) => {
            ledger["inFlightUntil"] = json!(0);
            return Ok(TaskPart::Inactive);
        }
        Err(error) => {
            if let Ok(Some(after)) = find_daily_task(&snapshot.secret) {
                if is_task_completed(&after) {
                    ledger["inFlightUntil"] = json!(0);
                    return Ok(TaskPart::Claimed {
                        credit: checkin_card::positive_points(&after["reward_points"])
                            .or(task_points),
                        streak: None,
                        server_verified: true,
                    });
                }
            }
            ledger["inFlightUntil"] = json!(0);
            return Ok(TaskPart::Failed {
                message: format!("每日签到请求失败（{}）", error.message),
            });
        }
    };
    ensure_same(snapshot, "AutoClaw 账号已变化，已中止每日签到核对")?;

    let data = &payload["data"];
    if !data.is_object() {
        ledger["inFlightUntil"] = json!(0);
        return Ok(TaskPart::Failed {
            message: "每日签到未返回有效任务结果".into(),
        });
    }
    let points = checkin_card::positive_points(&data["reward_points"]).or(task_points);
    let already = data["already_completed"] == true;
    let streak = util::integer(&data["continuous_days"])
        .and_then(|days| (days > 0).then(|| u32::try_from(days).ok()).flatten());

    let mut verified = match find_daily_task(&snapshot.secret) {
        Ok(Some(after)) => Some(is_task_completed(&after)),
        Ok(None) => None,
        Err(error) if is_fatal_error(&error) => return Err(error),
        Err(_) => None,
    };
    if verified == Some(false) {
        sdk::sleep(800)?;
        ensure_same(snapshot, "AutoClaw 账号已变化，已中止每日签到复核")?;
        verified = match find_daily_task(&snapshot.secret) {
            Ok(Some(after)) => Some(is_task_completed(&after)),
            Ok(None) => None,
            Err(error) if is_fatal_error(&error) => return Err(error),
            Err(_) => None,
        };
    }
    ledger["inFlightUntil"] = json!(0);

    match verified {
        Some(true) => {
            if already {
                Ok(TaskPart::Done {
                    credit: points,
                    streak,
                })
            } else {
                Ok(TaskPart::Claimed {
                    credit: points,
                    streak,
                    server_verified: true,
                })
            }
        }
        Some(false) => Ok(TaskPart::Failed {
            message: "每日签到提交后复核任务状态仍未完成，请稍后重试".into(),
        }),
        None => {
            if already {
                Ok(TaskPart::Done {
                    credit: points,
                    streak,
                })
            } else if points.is_some() || data["success"] == true {
                Ok(TaskPart::Claimed {
                    credit: points,
                    streak,
                    server_verified: false,
                })
            } else {
                Ok(TaskPart::Pending {
                    message: "每日签到结果尚未确认，稍后只读核对任务状态".into(),
                })
            }
        }
    }
}

fn find_daily_task(secret: &Value) -> Result<Option<Value>> {
    let payload = client::get(TASK_LIST, &account::access(secret), "任务列表查询")?;
    client::business(&payload, "查询任务列表")?;
    let Some(tasks) = payload["data"].as_array() else {
        return Err(Error::http(502, "AutoClaw 任务列表缺少有效数组"));
    };
    Ok(tasks
        .iter()
        .find(|task| task["task_id"] == "daily_signin")
        .cloned())
}

fn is_task_completed(task: &Value) -> bool {
    task["completed"] == true
        || matches!(
            util::text(task, &["status"]).to_ascii_lowercase().as_str(),
            "completed" | "claimed" | "done"
        )
}

fn merge_parts(
    card: &CardPart,
    task: &TaskPart,
    observed_credit: Option<i64>,
    credit_note: Option<&str>,
    now: i64,
) -> MergedReport {
    if let CardPart::DayNotTurned { biz_date } = card {
        return MergedReport {
            outcome: "inactive",
            credit: None,
            streak: None,
            message: format!("官方签到尚未跨日（服务端日期 {biz_date}），稍后自动重试"),
            retry_at: Some(now + RETRY_DELAY_MS),
            verified: false,
        };
    }

    let rank = |outcome: &str| match outcome {
        "failed" => 0,
        "pending" => 1,
        "claimed" => 2,
        "done" => 3,
        "ineligible" => 4,
        _ => 5,
    };
    let card_state = match card {
        CardPart::Failed { .. } => "failed",
        CardPart::Pending { .. } => "pending",
        CardPart::Claimed { .. } => "claimed",
        CardPart::Done { .. } => "done",
        CardPart::Ineligible { .. } => "ineligible",
        CardPart::Inactive | CardPart::DayNotTurned { .. } => "inactive",
    };
    let task_state = match task {
        TaskPart::Failed { .. } => "failed",
        TaskPart::Pending { .. } => "pending",
        TaskPart::Claimed { .. } => "claimed",
        TaskPart::Done { .. } => "done",
        TaskPart::Inactive => "inactive",
    };
    let best = if rank(card_state) <= rank(task_state) {
        card_state
    } else {
        task_state
    };
    let (outcome, retry_at) = match best {
        "failed" => ("failed", Some(now + RETRY_DELAY_MS)),
        "pending" => ("inactive", Some(now + RETRY_DELAY_MS)),
        "claimed" => ("claimed", None),
        "done" => ("done", None),
        "ineligible" => ("ineligible", None),
        _ => ("inactive", None),
    };

    let reported_claimed = [
        card.is_claimed().then(|| card.credit()).flatten(),
        task.is_claimed().then(|| task.credit()).flatten(),
    ]
    .into_iter()
    .flatten()
    .fold(0_i64, i64::saturating_add);
    let credit = if outcome == "claimed" {
        if reported_claimed > 0 {
            Some(reported_claimed)
        } else {
            observed_credit.filter(|points| *points > 0)
        }
    } else {
        None
    };
    let streak = card.streak().or_else(|| task.streak());

    let mut segments = Vec::new();
    if let Some(text) = card.summary() {
        segments.push(text);
    }
    if let Some(text) = task.summary() {
        if !segments.contains(&text) {
            segments.push(text);
        }
    }
    let mut message = if segments.is_empty() {
        match outcome {
            "claimed" => "签到成功".into(),
            "done" => "今天已签到".into(),
            "ineligible" => "该账号暂不符合签到条件".into(),
            "inactive" => "当前没有可参与的签到活动".into(),
            _ => "签到未完成，请稍后重试".into(),
        }
    } else if outcome == "done" {
        format!("今天已签到（{}）", segments.join(" · "))
    } else {
        segments.join(" · ")
    };
    if let Some(note) = credit_note.filter(|note| !note.is_empty()) {
        message = format!("{message}（{note}）");
    }

    let verified = match outcome {
        "claimed" => observed_credit.is_some() || credit_note.is_some(),
        "done" => card.is_done() || matches!(task, TaskPart::Done { .. }),
        _ => false,
    };

    MergedReport {
        outcome,
        credit,
        streak,
        message,
        retry_at,
        verified,
    }
}

fn run_promotion(snapshot: &account::Snapshot, ledger: &mut Value) -> Result<Value> {
    let mut reward = match promotion::today(&snapshot.secret) {
        Ok(value) => value,
        Err(error) if error.code.as_deref() == Some("forbidden") => return Err(error),
        Err(_) => Value::Null,
    };
    if reward["granted"] == false
        && sdk::now().saturating_sub(ledger["promotionAttemptAt"].as_i64().unwrap_or(0))
            >= RETRY_DELAY_MS
    {
        ensure_same(snapshot, "AutoClaw 账号已变化，未触发旧账号活动")?;
        ledger["promotionAttemptAt"] = json!(sdk::now());
        save(ledger)?;
        match promotion::activate(&snapshot.secret) {
            Ok(()) => {
                sdk::sleep(1500)?;
                match promotion::today(&snapshot.secret) {
                    Ok(value) => reward = value,
                    Err(error) if error.code.as_deref() == Some("forbidden") => return Err(error),
                    Err(_) => {}
                }
            }
            Err(error) if error.code.as_deref() == Some("forbidden") => return Err(error),
            Err(error) => {
                reward = json!({ "granted": false, "error": error.message });
            }
        }
    }
    Ok(reward)
}

fn attach_promotion(report: &mut MergedReport, reward: &Value) {
    if reward["granted"] == true {
        if let Some(points) = checkin_card::positive_points(&reward["points"]) {
            if !report.message.is_empty() {
                report.message = format!("{}（活动福利 +{points} 已到账）", report.message);
            }
        }
    }
}

fn build_output(merged: &MergedReport, details: Value) -> Value {
    let credit = merged
        .credit
        .filter(|points| *points > 0)
        .map(|points| format!("{points} 积分"));
    json!({
        "outcome": merged.outcome,
        "message": merged.message,
        "credit": credit,
        "streak": merged.streak,
        "retryAt": merged.retry_at,
        "details": details,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merges_card_and_task_credits_and_failures_honestly() {
        let both = merge_parts(
            &CardPart::Claimed {
                credit: Some(300),
                streak: Some(2),
                server_verified: true,
            },
            &TaskPart::Claimed {
                credit: Some(400),
                streak: Some(1),
                server_verified: true,
            },
            Some(700),
            Some("已核对积分到账 +700"),
            1000,
        );
        assert_eq!(both.outcome, "claimed");
        assert_eq!(both.credit, Some(700));
        assert_eq!(both.streak, Some(2));
        assert!(both.message.contains("连续签到 +300"));
        assert!(both.message.contains("每日签到 +400"));
        assert!(both.message.contains("已核对积分到账 +700"));

        let partial = merge_parts(
            &CardPart::Claimed {
                credit: Some(300),
                streak: Some(1),
                server_verified: true,
            },
            &TaskPart::Failed {
                message: "每日签到提交后复核任务状态仍未完成，请稍后重试".into(),
            },
            Some(300),
            None,
            1000,
        );
        assert_eq!(partial.outcome, "failed");
        assert!(partial.retry_at.is_some());
        assert!(partial.message.contains("连续签到 +300"));
        assert!(partial.message.contains("复核任务状态仍未完成"));
    }

    #[test]
    fn day_not_turned_schedules_retry_instead_of_marking_done() {
        let midnight = merge_parts(
            &CardPart::DayNotTurned {
                biz_date: "2026-11-30".into(),
            },
            &TaskPart::Inactive,
            None,
            None,
            10_000,
        );
        assert_eq!(midnight.outcome, "inactive");
        assert_eq!(midnight.retry_at, Some(10_000 + RETRY_DELAY_MS));
        assert!(!midnight.verified);
    }

    #[test]
    fn retired_legacy_task_endpoint_degrades_to_inactive_without_failing_card() {
        assert!(is_endpoint_retired(&Error::http(404, "404 page not found")));
        assert!(is_endpoint_retired(&Error::http(410, "gone")));
        assert!(!is_endpoint_retired(&Error::http(401, "unauthorized")));
        assert!(!is_endpoint_retired(&Error::http(500, "server error")));

        let claimed = merge_parts(
            &CardPart::Claimed {
                credit: Some(600),
                streak: Some(1),
                server_verified: true,
            },
            &TaskPart::Inactive,
            Some(600),
            Some("已核对积分到账 +600"),
            10_000,
        );
        assert_eq!(claimed.outcome, "claimed");
        assert_eq!(claimed.credit, Some(600));
        assert_eq!(claimed.streak, Some(1));
        assert_eq!(claimed.retry_at, None);
        assert!(claimed.verified);
        assert!(claimed.message.contains("连续签到 +600"));
        assert!(claimed.message.contains("已核对积分到账 +600"));

        let done = merge_parts(
            &CardPart::Done {
                credit: Some(300),
                streak: Some(5),
            },
            &TaskPart::Inactive,
            None,
            None,
            10_000,
        );
        assert_eq!(done.outcome, "done");
        assert_eq!(done.retry_at, None);
        assert!(done.verified);
        assert!(done.message.contains("今天已签到"));
    }
}
