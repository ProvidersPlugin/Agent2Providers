use super::*;
use std::cell::Cell;
use std::collections::VecDeque;
use std::rc::Rc;

struct FakeLock {
    held: Rc<Cell<bool>>,
}

impl Drop for FakeLock {
    fn drop(&mut self) {
        self.held.set(false);
    }
}

struct FakeRuntime {
    now_ms: i64,
    lock_held: Rc<Cell<bool>>,
    captchas: VecDeque<Result<String>>,
    submits: VecDeque<Result<ClaimSubmit>>,
    refreshes: VecDeque<Result<PrepareOutcome>>,
    bills: VecDeque<Result<Vec<Value>>>,
    submitted_pairs: Vec<(String, String)>,
    captcha_waits: Vec<bool>,
    refresh_count: usize,
    bills_count: usize,
    cleared_unconfirmed: bool,
    persisted: Vec<(&'static str, Value)>,
}

impl FakeRuntime {
    fn new(now_ms: i64) -> Self {
        Self {
            now_ms,
            lock_held: Rc::new(Cell::new(false)),
            captchas: VecDeque::new(),
            submits: VecDeque::new(),
            refreshes: VecDeque::new(),
            bills: VecDeque::new(),
            submitted_pairs: Vec::new(),
            captcha_waits: Vec::new(),
            refresh_count: 0,
            bills_count: 0,
            cleared_unconfirmed: false,
            persisted: Vec::new(),
        }
    }
}

impl ClaimRuntime for FakeRuntime {
    type Lock = FakeLock;

    fn now(&mut self) -> i64 {
        self.now_ms
    }

    fn acquire_captcha(&mut self, wait_for_client: bool, _deadline: i64) -> Result<String> {
        assert!(
            !self.lock_held.get(),
            "发起人机验证前必须已释放账号锁"
        );
        self.captcha_waits.push(wait_for_client);
        self.captchas
            .pop_front()
            .unwrap_or_else(|| Ok(format!("captcha-{}", self.captcha_waits.len())))
    }

    fn lock_account(&mut self) -> Result<Self::Lock> {
        assert!(!self.lock_held.get(), "不允许重复嵌套申请账号锁");
        self.lock_held.set(true);
        Ok(FakeLock {
            held: Rc::clone(&self.lock_held),
        })
    }

    fn completed_today(&mut self, _lock: &Self::Lock) -> Result<Option<Value>> {
        Ok(None)
    }

    fn submit_claim(
        &mut self,
        _lock: &Self::Lock,
        claim_token: &str,
        captcha_param: &str,
    ) -> Result<ClaimSubmit> {
        assert!(self.lock_held.get(), "提交 daily-claim 时必须持有账号锁");
        self.submitted_pairs
            .push((claim_token.to_string(), captcha_param.to_string()));
        self.submits
            .pop_front()
            .expect("测试应预设足够的 submit_claim 结果")
    }

    fn refresh_prepare(&mut self, _lock: &Self::Lock) -> Result<PrepareOutcome> {
        assert!(self.lock_held.get(), "刷新 prepare 时必须持有账号锁");
        self.refresh_count += 1;
        self.refreshes
            .pop_front()
            .expect("测试应预设足够的 refresh_prepare 结果")
    }

    fn fetch_bills(&mut self, _lock: &Self::Lock) -> Result<Vec<Value>> {
        assert!(self.lock_held.get(), "账单复查兜底时必须持有账号锁");
        self.bills_count += 1;
        self.bills.pop_front().unwrap_or_else(|| Ok(Vec::new()))
    }

    fn clear_unconfirmed(&mut self) {
        self.cleared_unconfirmed = true;
    }

    fn check_lock_snapshot(&mut self, _lock: &Self::Lock) -> Result<()> {
        Ok(())
    }

    fn persist_report(
        &mut self,
        _lock: &Self::Lock,
        ledger_status: &'static str,
        report: &mut Value,
    ) -> Result<()> {
        self.persisted.push((ledger_status, report.clone()));
        Ok(())
    }
}

fn claimed_submit(points: i64, settings: &Value) -> ClaimSubmit {
    ClaimSubmit::Done(
        build_report(
            "claimed",
            points,
            false,
            format!("今日积分 +{points}"),
            Vec::new(),
            settings,
            None,
        ),
        "claimed",
    )
}

#[test]
fn classifies_1000201_as_captcha_retry_and_1000203_1000207_as_token_expired() {
    assert!(matches!(
        classify_submit_code(Some(1_000_201)),
        Some(ClaimSubmit::CaptchaRetry)
    ));
    assert!(matches!(
        classify_submit_code(Some(1_000_203)),
        Some(ClaimSubmit::TokenExpired)
    ));
    assert!(matches!(
        classify_submit_code(Some(1_000_207)),
        Some(ClaimSubmit::TokenExpired)
    ));
    assert!(classify_submit_code(Some(1_000_202)).is_none());
    assert!(classify_submit_code(Some(1_000_204)).is_none());
    assert!(classify_submit_code(Some(0)).is_none());
}

#[test]
fn token_expired_auto_refreshes_prepare_and_succeeds_with_new_claim_token() {
    let settings = json!({ "daily_point_claim": { "enabled": true, "status": "claimable" } });
    let mut rt = FakeRuntime::new(1_000);
    let deadline = 1_000 + CHECKIN_BUDGET_MS;

    // 第一轮 1000201（复用旧 token），第二轮 1000203/1000207（自动 prepare 拿新 token），第三轮成功
    rt.submits.push_back(Ok(ClaimSubmit::CaptchaRetry));
    rt.submits.push_back(Ok(ClaimSubmit::TokenExpired));
    rt.submits.push_back(Ok(claimed_submit(200, &settings)));
    rt.refreshes.push_back(Ok(PrepareOutcome::Token {
        claim_token: "tok-fresh-2".into(),
        expected_points: Some(200),
    }));

    let report = drive_claim_attempts(&mut rt, true, deadline, "tok-initial-1".into(), &settings)
        .expect("刷新凭证后二次提交应成功");

    assert_eq!(report["outcome"], json!("claimed"));
    assert_eq!(report["success"], json!(true));
    assert_eq!(report["message"], json!("今日积分 +200"));
    assert_eq!(rt.refresh_count, 1);
    assert_eq!(rt.bills_count, 0);
    assert_eq!(
        rt.submitted_pairs,
        vec![
            ("tok-initial-1".into(), "captcha-1".into()),
            ("tok-initial-1".into(), "captcha-2".into()),
            ("tok-fresh-2".into(), "captcha-3".into()),
        ]
    );
    assert_eq!(rt.captcha_waits, vec![true, true, true]);
    assert_eq!(rt.persisted.len(), 1);
    assert_eq!(rt.persisted[0].0, "claimed");
}

#[test]
fn token_expired_stops_at_refresh_limit_and_falls_back_to_bills_when_unclaimed() {
    let settings = json!({ "daily_point_claim": { "enabled": true, "status": "claimable" } });
    let mut rt = FakeRuntime::new(1_000);
    let deadline = 1_000 + CHECKIN_BUDGET_MS;

    // 连续三次返回 1000203/1000207：最多刷新 MAX_TOKEN_REFRESH_ATTEMPTS（2 次），第三次耗尽退出
    rt.submits.push_back(Ok(ClaimSubmit::TokenExpired));
    rt.submits.push_back(Ok(ClaimSubmit::TokenExpired));
    rt.submits.push_back(Ok(ClaimSubmit::TokenExpired));
    rt.refreshes.push_back(Ok(PrepareOutcome::Token {
        claim_token: "tok-2".into(),
        expected_points: None,
    }));
    rt.refreshes.push_back(Ok(PrepareOutcome::Token {
        claim_token: "tok-3".into(),
        expected_points: None,
    }));
    rt.bills.push_back(Ok(Vec::new()));

    let report = drive_claim_attempts(&mut rt, false, deadline, "tok-1".into(), &settings)
        .expect("刷新次数耗尽应优雅返回失败报告");

    assert_eq!(report["outcome"], json!("captcha"));
    assert_eq!(report["message"], json!("本次领取凭证已失效，请重新签到"));
    assert_eq!(rt.refresh_count, MAX_TOKEN_REFRESH_ATTEMPTS);
    assert_eq!(rt.bills_count, 1);
    assert_eq!(
        rt.submitted_pairs,
        vec![
            ("tok-1".into(), "captcha-1".into()),
            ("tok-2".into(), "captcha-2".into()),
            ("tok-3".into(), "captcha-3".into()),
        ]
    );
    assert_eq!(rt.captcha_waits, vec![false, true, true]);
    assert_eq!(rt.persisted.len(), 1);
    assert_eq!(rt.persisted[0].0, "captcha");
}

#[test]
fn token_expired_exhausted_rechecks_bills_and_reports_claimed_when_points_arrived() {
    let settings = json!({ "daily_point_claim": { "enabled": true, "status": "claimable" } });
    // 剩余时间仅 25 秒（< MIN_TOKEN_REFRESH_REMAINING_MS），不再调 prepare，直接走账单复查兜底
    let mut rt = FakeRuntime::new(86_000);
    let deadline = 111_000;

    rt.submits.push_back(Ok(ClaimSubmit::TokenExpired));
    rt.bills
        .push_back(Ok(vec![json!({ "name": "每日积分发放", "points": 150 })]));

    let report = drive_claim_attempts(&mut rt, true, deadline, "tok-1".into(), &settings)
        .expect("账单已有入账时应兜底返回 claimed");

    assert_eq!(rt.refresh_count, 0, "剩余时间不足时不应徒劳调用 prepare");
    assert_eq!(rt.bills_count, 1);
    assert!(rt.cleared_unconfirmed);
    assert_eq!(report["outcome"], json!("claimed"));
    assert_eq!(report["success"], json!(true));
    assert_eq!(report["message"], json!("今日积分 +150"));
    assert_eq!(rt.persisted.len(), 1);
    assert_eq!(rt.persisted[0].0, "claimed");
}

#[test]
fn token_expired_refresh_receiving_1000204_done_returns_done_without_extra_captcha() {
    let settings = json!({ "daily_point_claim": { "enabled": true, "status": "claimable" } });
    let mut rt = FakeRuntime::new(1_000);
    let deadline = 1_000 + CHECKIN_BUDGET_MS;

    rt.submits.push_back(Ok(ClaimSubmit::TokenExpired));
    rt.refreshes.push_back(Ok(PrepareOutcome::Done(
        build_report(
            "done",
            100,
            true,
            "今日积分 +100".into(),
            vec![json!({ "name": "每日积分发放", "points": 100 })],
            &settings,
            None,
        ),
        "done",
    )));

    let report = drive_claim_attempts(&mut rt, true, deadline, "tok-1".into(), &settings)
        .expect("刷新 prepare 返回 1000204 应直接完成");

    assert_eq!(rt.refresh_count, 1);
    assert_eq!(rt.submitted_pairs.len(), 1);
    assert_eq!(report["outcome"], json!("done"));
    assert_eq!(report["alreadyCompleted"], json!(true));
    assert_eq!(rt.persisted.len(), 1);
    assert_eq!(rt.persisted[0].0, "done");
}

#[test]
fn pure_captcha_retry_keeps_three_attempt_limit_without_prepare_refresh() {
    let settings = json!({ "daily_point_claim": { "enabled": true, "status": "claimable" } });
    let mut rt = FakeRuntime::new(1_000);
    let deadline = 1_000 + CHECKIN_BUDGET_MS;

    rt.submits.push_back(Ok(ClaimSubmit::CaptchaRetry));
    rt.submits.push_back(Ok(ClaimSubmit::CaptchaRetry));
    rt.submits.push_back(Ok(ClaimSubmit::CaptchaRetry));

    let report = drive_claim_attempts(&mut rt, true, deadline, "tok-1".into(), &settings)
        .expect("连续 3 次 1000201 应返回人机验证未通过");

    assert_eq!(rt.refresh_count, 0);
    assert_eq!(rt.submitted_pairs.len(), MAX_CAPTCHA_ATTEMPTS);
    assert_eq!(report["outcome"], json!("captcha"));
    assert_eq!(
        report["message"],
        json!("人机验证未通过，请重新签到并完成验证")
    );
    assert_eq!(rt.persisted.len(), 1);
    assert_eq!(rt.persisted[0].0, "captcha");
}

#[test]
fn token_expired_refresh_propagates_401_auth_error() {
    let settings = json!({ "daily_point_claim": { "enabled": true, "status": "claimable" } });
    let mut rt = FakeRuntime::new(1_000);
    let deadline = 1_000 + CHECKIN_BUDGET_MS;

    rt.submits.push_back(Ok(ClaimSubmit::TokenExpired));
    rt.refreshes
        .push_back(Err(Error::http(401, "小浣熊登录态已过期")));

    let err = drive_claim_attempts(&mut rt, true, deadline, "tok-1".into(), &settings)
        .expect_err("刷新凭证遇到 401 必须透传鉴权错误");

    assert_eq!(err.status, Some(401));
    assert!(rt.persisted.is_empty());
}
