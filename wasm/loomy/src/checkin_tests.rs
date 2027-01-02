use super::*;
use agent2api_wasm_sdk::Error;
use std::cell::Cell;
use std::collections::VecDeque;
use std::rc::Rc;

struct TestLock {
    held: Rc<Cell<bool>>,
}

impl Drop for TestLock {
    fn drop(&mut self) {
        self.held.set(false);
    }
}

struct MockRuntime {
    now: i64,
    held: Rc<Cell<bool>>,
    summaries: VecDeque<std::result::Result<Value, WorkspaceError>>,
    inits: VecDeque<std::result::Result<Value, WorkspaceError>>,
    submits: VecDeque<std::result::Result<Value, WorkspaceError>>,
    verifications: VecDeque<Result<Geetest4Proof>>,
    verify_submits: VecDeque<std::result::Result<Value, WorkspaceError>>,
    submitted_calls: Vec<(String, Option<String>)>,
    verify_calls: Vec<(String, Geetest4Proof)>,
    acquire_calls: Vec<(String, String, String, bool, bool)>,
    init_count: usize,
    summary_count: usize,
}

impl MockRuntime {
    fn new(now: i64) -> Self {
        Self {
            now,
            held: Rc::new(Cell::new(false)),
            summaries: VecDeque::new(),
            inits: VecDeque::new(),
            submits: VecDeque::new(),
            verifications: VecDeque::new(),
            verify_submits: VecDeque::new(),
            submitted_calls: Vec::new(),
            verify_calls: Vec::new(),
            acquire_calls: Vec::new(),
            init_count: 0,
            summary_count: 0,
        }
    }
}

impl CheckinRuntime for MockRuntime {
    type Lock = TestLock;

    fn now(&mut self) -> i64 {
        self.now
    }

    fn lock_account(&mut self) -> Result<Self::Lock> {
        assert!(!self.held.get(), "account lock must not be acquired recursively");
        self.held.set(true);
        Ok(TestLock {
            held: Rc::clone(&self.held),
        })
    }

    fn fetch_summary(&mut self, _lock: &Self::Lock) -> std::result::Result<Value, WorkspaceError> {
        self.summary_count += 1;
        self.summaries
            .pop_front()
            .expect("unexpected fetch_summary call")
    }

    fn init_first_login(
        &mut self,
        _lock: &Self::Lock,
    ) -> std::result::Result<Value, WorkspaceError> {
        self.init_count += 1;
        self.inits
            .pop_front()
            .expect("unexpected init_first_login call")
    }

    fn submit_checkin(
        &mut self,
        _lock: &Self::Lock,
        business_date: &str,
        verification_id: Option<&str>,
    ) -> std::result::Result<Value, WorkspaceError> {
        assert!(self.held.get(), "submit_checkin must hold account lock");
        self.submitted_calls
            .push((business_date.to_string(), verification_id.map(str::to_string)));
        self.submits
            .pop_front()
            .expect("unexpected submit_checkin call")
    }

    fn acquire_verification(
        &mut self,
        plan_id: &str,
        plan_name: &str,
        captcha_id: &str,
        manual: bool,
        _deadline: i64,
    ) -> Result<Geetest4Proof> {
        let was_locked = self.held.get();
        self.acquire_calls.push((
            plan_id.to_string(),
            plan_name.to_string(),
            captcha_id.to_string(),
            manual,
            was_locked,
        ));
        assert!(
            !was_locked,
            "account lock MUST be released before interactive verification"
        );
        self.verifications
            .pop_front()
            .expect("unexpected acquire_verification call")
    }

    fn submit_verification(
        &mut self,
        _lock: &Self::Lock,
        verification_id: &str,
        proof: &Geetest4Proof,
    ) -> std::result::Result<Value, WorkspaceError> {
        assert!(self.held.get(), "submit_verification must hold account lock");
        self.verify_calls
            .push((verification_id.to_string(), proof.clone()));
        self.verify_submits
            .pop_front()
            .expect("unexpected submit_verification call")
    }
}

struct ClosureRuntime<FRead, FInit, FSubmit, FNow> {
    fetch_summary: FRead,
    init_first_login: FInit,
    submit_checkin: FSubmit,
    now_ms: FNow,
}

impl<FRead, FInit, FSubmit, FNow> CheckinRuntime for ClosureRuntime<FRead, FInit, FSubmit, FNow>
where
    FRead: FnMut() -> std::result::Result<Value, WorkspaceError>,
    FInit: FnMut() -> std::result::Result<Value, WorkspaceError>,
    FSubmit: FnMut(&str) -> std::result::Result<Value, WorkspaceError>,
    FNow: FnMut() -> i64,
{
    type Lock = ();

    fn now(&mut self) -> i64 {
        (self.now_ms)()
    }

    fn lock_account(&mut self) -> Result<Self::Lock> {
        Ok(())
    }

    fn fetch_summary(&mut self, _lock: &Self::Lock) -> std::result::Result<Value, WorkspaceError> {
        (self.fetch_summary)()
    }

    fn init_first_login(
        &mut self,
        _lock: &Self::Lock,
    ) -> std::result::Result<Value, WorkspaceError> {
        (self.init_first_login)()
    }

    fn submit_checkin(
        &mut self,
        _lock: &Self::Lock,
        business_date: &str,
        _verification_id: Option<&str>,
    ) -> std::result::Result<Value, WorkspaceError> {
        (self.submit_checkin)(business_date)
    }

    fn acquire_verification(
        &mut self,
        _plan_id: &str,
        _plan_name: &str,
        _captcha_id: &str,
        _manual: bool,
        _deadline: i64,
    ) -> Result<Geetest4Proof> {
        unreachable!("legacy test must not trigger verification")
    }

    fn submit_verification(
        &mut self,
        _lock: &Self::Lock,
        _verification_id: &str,
        _proof: &Geetest4Proof,
    ) -> std::result::Result<Value, WorkspaceError> {
        unreachable!("legacy test must not submit verification")
    }
}

fn run_checkin<FRead, FInit, FSubmit, FNow>(
    fetch_summary: FRead,
    init_first_login: FInit,
    submit_checkin: FSubmit,
    now_ms: FNow,
) -> Result<Value>
where
    FRead: FnMut() -> std::result::Result<Value, WorkspaceError>,
    FInit: FnMut() -> std::result::Result<Value, WorkspaceError>,
    FSubmit: FnMut(&str) -> std::result::Result<Value, WorkspaceError>,
    FNow: FnMut() -> i64,
{
    let mut runtime = ClosureRuntime {
        fetch_summary,
        init_first_login,
        submit_checkin,
        now_ms,
    };
    run_checkin_flow(&mut runtime, false, 1_798_358_400_000 + CHECKIN_BUDGET_MS)
}

fn available_summary(date: &str, daily: i64) -> Value {
    json!({
        "permanent": 1443,
        "daily": daily,
        "dailyCheckIn": { "status": "available", "amount": 5000, "businessDate": date }
    })
}

fn sample_proof(suffix: &str) -> Geetest4Proof {
    Geetest4Proof {
        lot_number: format!("lot-{suffix}"),
        captcha_output: format!("out-{suffix}"),
        pass_token: format!("tok-{suffix}"),
        gen_time: format!("179889000{suffix}"),
    }
}

fn challenge_err(status: u16, verification_id: &str, captcha_id: &str) -> WorkspaceError {
    WorkspaceError::Business {
        status,
        code: "FREE_REWARD_VERIFICATION_REQUIRED".into(),
        message: "请完成安全验证后领取奖励".into(),
        payload: json!({
            "success": false,
            "code": "FREE_REWARD_VERIFICATION_REQUIRED",
            "error": "请完成安全验证后领取奖励",
            "verificationId": verification_id,
            "captchaId": captcha_id
        }),
    }
}

// ---------- 原有 7 个单元测试（完整保留） ----------

#[test]
fn beijing_date_handles_utc_boundary_and_year_rollover() {
    let before_midnight = chrono::DateTime::parse_from_rfc3339("2026-12-31T15:59:59Z")
        .unwrap()
        .timestamp_millis();
    let after_midnight = chrono::DateTime::parse_from_rfc3339("2026-12-31T16:00:00Z")
        .unwrap()
        .timestamp_millis();
    assert_eq!(beijing_date(before_midnight), "2026-12-31");
    assert_eq!(beijing_date(after_midnight), "2027-01-01");
}

#[test]
fn already_claimed_inactive_and_unknown_never_post_checkin() {
    for (status, expected_outcome) in [
        ("claimed", "done"),
        ("inactive", "inactive"),
        ("paused", "ineligible"),
    ] {
        let mut submits = 0;
        let result = run_checkin(
            || {
                Ok(json!({
                    "permanent": 1443,
                    "daily": 5000,
                    "dailyCheckIn": { "status": status, "amount": 5000, "businessDate": "2026-12-27" }
                }))
            },
            || unreachable!("initialized account must not call first-login"),
            |_| {
                submits += 1;
                Ok(json!({}))
            },
            || 1_798_358_400_000,
        )
        .unwrap();
        assert_eq!(submits, 0, "status={status} should not submit checkin");
        assert_eq!(result["outcome"], expected_outcome);
        assert!(result["credit"].is_null());
    }
}

#[test]
fn available_submits_business_date_and_returns_claimed_with_credit() {
    let mut reads = 0;
    let mut submitted_date = String::new();
    let result = run_checkin(
        || {
            reads += 1;
            if reads == 1 {
                Ok(available_summary("2026-12-27", 0))
            } else {
                Ok(json!({
                    "permanent": 1443,
                    "daily": 5000,
                    "dailyCheckIn": { "status": "claimed", "amount": 5000, "businessDate": "2026-12-27" }
                }))
            }
        },
        || unreachable!(),
        |date| {
            submitted_date = date.to_string();
            Ok(json!({
                "dailyCheckIn": { "status": "claimed", "amount": 5000, "businessDate": date }
            }))
        },
        || 1_798_358_400_000,
    )
    .unwrap();
    assert_eq!(submitted_date, "2026-12-27");
    assert_eq!(reads, 2);
    assert_eq!(result["outcome"], "claimed");
    assert_eq!(result["credit"], "5000");
    assert!(result["message"].as_str().unwrap().contains("当前每日余额 5000"));
}

#[test]
fn date_changed_refreshes_summary_and_retries_once() {
    let mut reads = 0;
    let mut submitted = Vec::new();
    let result = run_checkin(
        || {
            reads += 1;
            let date = if reads == 1 { "2026-12-26" } else { "2026-12-27" };
            let status = if reads <= 2 { "available" } else { "claimed" };
            let daily = if reads <= 2 { 0 } else { 5000 };
            Ok(json!({
                "permanent": 1000,
                "daily": daily,
                "dailyCheckIn": { "status": status, "amount": 5000, "businessDate": date }
            }))
        },
        || unreachable!(),
        |date| {
            submitted.push(date.to_string());
            if submitted.len() == 1 {
                Err(WorkspaceError::Business {
                    status: 409,
                    code: "DAILY_CHECK_IN_DATE_CHANGED".into(),
                    message: "date changed".into(),
                    payload: Value::Null,
                })
            } else {
                Ok(json!({
                    "dailyCheckIn": { "status": "claimed", "amount": 5000, "businessDate": date }
                }))
            }
        },
        || 1_798_358_400_000,
    )
    .unwrap();
    assert_eq!(submitted, vec!["2026-12-26", "2026-12-27"]);
    assert_eq!(result["outcome"], "claimed");
    assert_eq!(result["credit"], "5000");
}

#[test]
fn maps_captcha_rejected_and_unconfirmed_without_false_positive() {
    let captcha = run_checkin(
        || Ok(available_summary("2026-12-27", 0)),
        || unreachable!(),
        |_| {
            Err(WorkspaceError::Business {
                status: 403,
                code: "FREE_REWARD_VERIFICATION_REQUIRED".into(),
                message: "captcha".into(),
                payload: Value::Null,
            })
        },
        || 1_798_358_400_000,
    )
    .unwrap();
    assert_eq!(captcha["outcome"], "captcha");

    let rejected = run_checkin(
        || Ok(available_summary("2026-12-27", 0)),
        || unreachable!(),
        |_| {
            Err(WorkspaceError::Business {
                status: 403,
                code: "FREE_REWARD_REJECTED".into(),
                message: "风控限制".into(),
                payload: Value::Null,
            })
        },
        || 1_798_358_400_000,
    )
    .unwrap();
    assert_eq!(rejected["outcome"], "ineligible");
    assert_eq!(rejected["message"], "风控限制");

    // 响应日期与提交日期不一致时绝不报成功。
    let mismatched = run_checkin(
        || Ok(available_summary("2026-12-27", 0)),
        || unreachable!(),
        |_| {
            Ok(json!({
                "dailyCheckIn": { "status": "claimed", "amount": 5000, "businessDate": "2026-12-26" }
            }))
        },
        || 1_798_358_400_000,
    )
    .unwrap();
    assert_eq!(mismatched["outcome"], "failed");
}

#[test]
fn empty_profile_calls_first_login_once_before_reading_summary() {
    let mut reads = 0;
    let mut inits = 0;
    let result = run_checkin(
        || {
            reads += 1;
            if reads == 1 {
                Ok(json!({}))
            } else {
                Ok(json!({
                    "permanent": 5000,
                    "daily": 5000,
                    "dailyCheckIn": { "status": "claimed", "amount": 5000, "businessDate": "2026-12-27" }
                }))
            }
        },
        || {
            inits += 1;
            Ok(json!({}))
        },
        |_| unreachable!(),
        || 1_798_358_400_000,
    )
    .unwrap();
    assert_eq!(inits, 1);
    assert_eq!(reads, 2);
    assert_eq!(result["outcome"], "done");
}

#[test]
fn auth_error_propagates_to_host_for_relogin() {
    let err = run_checkin(
        || {
            Err(WorkspaceError::Auth(
                Error::http(401, "expired").with_code("loomy_authentication"),
            ))
        },
        || unreachable!(),
        |_| unreachable!(),
        || 1_798_358_400_000,
    )
    .unwrap_err();
    assert_eq!(err.status, Some(401));
    assert_eq!(err.code.as_deref(), Some("loomy_authentication"));
}

// ---------- 新增 geetest4 交互式验证单元测试 ----------

#[test]
fn verification_challenge_releases_lock_verifies_and_retries_with_header() {
    let now = 1_798_358_400_000;
    let captcha_id = "e413ccd653dcac337756536bc4d32413";
    let proof = sample_proof("1");
    let mut rt = MockRuntime::new(now);
    rt.summaries.push_back(Ok(available_summary("2026-12-27", 0)));
    rt.summaries.push_back(Ok(json!({
        "permanent": 1443,
        "daily": 5000,
        "dailyCheckIn": { "status": "claimed", "amount": 5000, "businessDate": "2026-12-27" }
    })));
    rt.submits
        .push_back(Err(challenge_err(409, "ver-001", captcha_id)));
    rt.verifications.push_back(Ok(proof.clone()));
    rt.verify_submits.push_back(Ok(Value::Null));
    rt.submits.push_back(Ok(json!({
        "dailyCheckIn": { "status": "claimed", "amount": 5000, "businessDate": "2026-12-27" }
    })));

    let result = run_checkin_flow(&mut rt, true, now + CHECKIN_BUDGET_MS).unwrap();
    assert_eq!(result["outcome"], "claimed");
    assert_eq!(result["credit"], "5000");
    assert!(result["message"].as_str().unwrap().contains("当前每日余额 5000"));
    assert_eq!(rt.acquire_calls.len(), 1);
    assert_eq!(
        rt.acquire_calls[0],
        (
            "daily_checkin:2026-12-27".into(),
            "每日积分签到（+5000 积分）".into(),
            captcha_id.into(),
            true,
            false
        )
    );
    assert_eq!(rt.verify_calls, vec![("ver-001".into(), proof)]);
    assert_eq!(
        rt.submitted_calls,
        vec![
            ("2026-12-27".into(), None),
            ("2026-12-27".into(), Some("ver-001".into())),
        ]
    );
    assert!(!rt.held.get());
}

#[test]
fn verification_428_returns_captcha_without_verify_or_retry() {
    let now = 1_798_358_400_000;
    let mut rt = MockRuntime::new(now);
    rt.summaries.push_back(Ok(available_summary("2026-12-27", 0)));
    rt.submits.push_back(Err(challenge_err(
        409,
        "ver-001",
        "e413ccd653dcac337756536bc4d32413",
    )));
    rt.verifications
        .push_back(Err(Error::http(428, "已取消每日签到安全验证")));

    let result = run_checkin_flow(&mut rt, false, now + CHECKIN_BUDGET_MS).unwrap();
    assert_eq!(result["outcome"], "captcha");
    assert_eq!(result["message"], "已取消每日签到安全验证");
    assert_eq!(rt.verify_calls.len(), 0);
    assert_eq!(rt.submitted_calls, vec![("2026-12-27".into(), None)]);
    assert!(!rt.held.get());
}

#[test]
fn missing_or_invalid_challenge_falls_back_to_captcha_without_opening_lease() {
    let now = 1_798_358_400_000;
    for payload in [
        json!({ "success": false, "code": "FREE_REWARD_VERIFICATION_REQUIRED" }),
        json!({
            "success": false,
            "code": "FREE_REWARD_VERIFICATION_REQUIRED",
            "data": { "verificationId": "ver-1" }
        }),
        json!({
            "success": false,
            "code": "FREE_REWARD_VERIFICATION_REQUIRED",
            "details": { "verificationId": "ver-1", "captchaId": "bad/id" }
        }),
    ] {
        let mut rt = MockRuntime::new(now);
        rt.summaries.push_back(Ok(available_summary("2026-12-27", 0)));
        rt.submits.push_back(Err(WorkspaceError::Business {
            status: 409,
            code: "FREE_REWARD_VERIFICATION_REQUIRED".into(),
            message: "请完成安全验证".into(),
            payload,
        }));
        let result = run_checkin_flow(&mut rt, true, now + CHECKIN_BUDGET_MS).unwrap();
        assert_eq!(result["outcome"], "captcha");
        assert!(rt.acquire_calls.is_empty());
        assert!(rt.verify_calls.is_empty());
        assert_eq!(rt.submitted_calls.len(), 1);
    }

    // 兼容从 /data 与 /details 提取合法挑战字段。
    assert_eq!(
        extract_verification_challenge(&json!({
            "data": { "verificationId": "v-data", "captchaId": "cap_data" }
        })),
        Some(VerificationChallenge {
            verification_id: "v-data".into(),
            captcha_id: "cap_data".into(),
        })
    );
    assert_eq!(
        extract_verification_challenge(&json!({
            "details": { "verificationId": "v-details", "captchaId": "cap-details" }
        })),
        Some(VerificationChallenge {
            verification_id: "v-details".into(),
            captcha_id: "cap-details".into(),
        })
    );
}

#[test]
fn verify_business_failure_returns_captcha_and_401_propagates() {
    let now = 1_798_358_400_000;
    let captcha_id = "e413ccd653dcac337756536bc4d32413";

    let mut failed_rt = MockRuntime::new(now);
    failed_rt
        .summaries
        .push_back(Ok(available_summary("2026-12-27", 0)));
    failed_rt
        .submits
        .push_back(Err(challenge_err(409, "ver-001", captcha_id)));
    failed_rt.verifications.push_back(Ok(sample_proof("1")));
    failed_rt.verify_submits.push_back(Err(WorkspaceError::Business {
        status: 400,
        code: "VERIFICATION_FAILED".into(),
        message: "校验未通过".into(),
        payload: json!({ "success": false, "code": "VERIFICATION_FAILED" }),
    }));

    let result = run_checkin_flow(&mut failed_rt, true, now + CHECKIN_BUDGET_MS).unwrap();
    assert_eq!(result["outcome"], "captcha");
    assert_eq!(result["message"], "校验未通过");
    assert_eq!(failed_rt.submitted_calls.len(), 1);
    assert!(!failed_rt.held.get());

    let mut auth_rt = MockRuntime::new(now);
    auth_rt
        .summaries
        .push_back(Ok(available_summary("2026-12-27", 0)));
    auth_rt
        .submits
        .push_back(Err(challenge_err(409, "ver-001", captcha_id)));
    auth_rt.verifications.push_back(Ok(sample_proof("2")));
    auth_rt.verify_submits.push_back(Err(WorkspaceError::Auth(
        Error::http(401, "expired").with_code("loomy_authentication"),
    )));

    let err = run_checkin_flow(&mut auth_rt, true, now + CHECKIN_BUDGET_MS).unwrap_err();
    assert_eq!(err.status, Some(401));
    assert_eq!(err.code.as_deref(), Some("loomy_authentication"));
    assert_eq!(auth_rt.submitted_calls.len(), 1);
}

#[test]
fn retry_challenge_runs_second_round_and_stops_when_exhausted_or_low_budget() {
    let now = 1_798_358_400_000;
    let captcha_id = "e413ccd653dcac337756536bc4d32413";
    let proof1 = sample_proof("1");
    let proof2 = sample_proof("2");

    // 第 2 轮成功（锁释放、携带新 verificationId）。
    let mut ok_rt = MockRuntime::new(now);
    ok_rt
        .summaries
        .push_back(Ok(available_summary("2026-12-27", 0)));
    ok_rt.summaries.push_back(Ok(json!({
        "permanent": 1000,
        "daily": 5000,
        "dailyCheckIn": { "status": "claimed", "amount": 5000, "businessDate": "2026-12-27" }
    })));
    ok_rt
        .submits
        .push_back(Err(challenge_err(409, "ver-1", captcha_id)));
    ok_rt.verifications.push_back(Ok(proof1.clone()));
    ok_rt.verify_submits.push_back(Ok(Value::Null));
    ok_rt
        .submits
        .push_back(Err(challenge_err(409, "ver-2", captcha_id)));
    ok_rt.verifications.push_back(Ok(proof2.clone()));
    ok_rt.verify_submits.push_back(Ok(Value::Null));
    ok_rt.submits.push_back(Ok(json!({
        "dailyCheckIn": { "status": "claimed", "amount": 5000, "businessDate": "2026-12-27" }
    })));

    let result = run_checkin_flow(&mut ok_rt, false, now + CHECKIN_BUDGET_MS).unwrap();
    assert_eq!(result["outcome"], "claimed");
    assert_eq!(ok_rt.acquire_calls.len(), 2);
    assert!(!ok_rt.acquire_calls[0].3);
    assert!(ok_rt.acquire_calls[1].3); // 第 2 轮强制 wait_for_client
    assert_eq!(
        ok_rt.verify_calls,
        vec![("ver-1".into(), proof1.clone()), ("ver-2".into(), proof2)]
    );
    assert_eq!(
        ok_rt.submitted_calls,
        vec![
            ("2026-12-27".into(), None),
            ("2026-12-27".into(), Some("ver-1".into())),
            ("2026-12-27".into(), Some("ver-2".into())),
        ]
    );

    // 超过 MAX_VERIFICATION_ATTEMPTS 收敛为 captcha。
    let mut exhausted_rt = MockRuntime::new(now);
    exhausted_rt
        .summaries
        .push_back(Ok(available_summary("2026-12-27", 0)));
    exhausted_rt
        .submits
        .push_back(Err(challenge_err(409, "ver-1", captcha_id)));
    exhausted_rt.verifications.push_back(Ok(proof1.clone()));
    exhausted_rt.verify_submits.push_back(Ok(Value::Null));
    exhausted_rt
        .submits
        .push_back(Err(challenge_err(409, "ver-2", captcha_id)));
    exhausted_rt.verifications.push_back(Ok(sample_proof("2")));
    exhausted_rt.verify_submits.push_back(Ok(Value::Null));
    exhausted_rt
        .submits
        .push_back(Err(challenge_err(409, "ver-3", captcha_id)));

    let exhausted =
        run_checkin_flow(&mut exhausted_rt, true, now + CHECKIN_BUDGET_MS).unwrap();
    assert_eq!(exhausted["outcome"], "captcha");
    assert_eq!(exhausted_rt.acquire_calls.len(), 2);

    // 预算不足 30 秒时不再发起第 2 轮。
    let mut low_budget_rt = MockRuntime::new(now);
    low_budget_rt
        .summaries
        .push_back(Ok(available_summary("2026-12-27", 0)));
    low_budget_rt
        .submits
        .push_back(Err(challenge_err(409, "ver-1", captcha_id)));
    low_budget_rt.verifications.push_back(Ok(proof1));
    low_budget_rt.verify_submits.push_back(Ok(Value::Null));
    low_budget_rt
        .submits
        .push_back(Err(challenge_err(409, "ver-2", captcha_id)));

    let low = run_checkin_flow(&mut low_budget_rt, true, now + 29_999).unwrap();
    assert_eq!(low["outcome"], "captcha");
    assert_eq!(low_budget_rt.acquire_calls.len(), 1);
}
