use super::*;

#[test]
fn session_usage_only_retries_5xx_statuses() {
    for status in [400, 401, 403, 404, 429] {
        assert!(!should_retry_session_usage_status(status));
    }
    for status in [500, 502, 503, 504] {
        assert!(should_retry_session_usage_status(status));
    }
}

#[test]
fn v3_preference_window_enforces_binding_and_one_hour_ttl() {
    let now = 1_766_724_000_000_i64;
    let state = json!({ "binding": "bind-a", "at": now - 10_000 });
    assert!(is_v3_preferred_at(&state, "bind-a", now));
    assert!(!is_v3_preferred_at(&state, "bind-b", now));
    assert!(!is_v3_preferred_at(&state, "bind-a", now + V3_HOLD_MS));
    assert!(!is_v3_preferred_at(
        &json!({ "binding": "bind-a", "at": 0 }),
        "bind-a",
        now
    ));
}

#[test]
fn classifies_request_level_vs_channel_level_errors() {
    assert!(is_request_level_error(&errors::upstream(
        200,
        &json!({ "code": 4001 })
    )));
    let too_large = errors::upstream(200, &json!({ "code": 4026 }));
    assert_eq!(too_large.code.as_deref(), Some("trae_input_too_large"));
    assert!(is_request_level_error(&too_large));
    let compact = errors::compaction_required();
    assert_eq!(compact.status, Some(413));
    assert_eq!(compact.code.as_deref(), Some("trae_compaction_required"));
    assert!(is_request_level_error(&compact));
    assert!(should_retry_after_compaction(&compact, false, false));
    assert!(!should_retry_after_compaction(&compact, true, false));
    assert!(!should_retry_after_compaction(&compact, false, true));
    assert!(!should_retry_after_compaction(&too_large, false, false));
    assert!(should_fallback_full_on_resume_error(&compact));
    assert!(should_fallback_full_on_resume_error(&errors::upstream(
        500,
        &json!({ "code": 5300001 })
    )));
    assert!(!should_fallback_full_on_resume_error(&errors::expired()));
    assert!(!should_fallback_full_on_resume_error(
        &Error::http(499, "cancel").with_code("aborted")
    ));
    assert!(is_request_level_error(&errors::upstream(
        400,
        &json!({ "providerCode": "trae_v5_stall" })
    )));
    assert!(is_request_level_error(
        &Error::http(502, "too large").with_code("trae_v5_event_too_large")
    ));
    assert!(is_request_level_error(&errors::upstream(
        403,
        &json!({ "providerCode": "trae_content_blocked" })
    )));
    assert!(!is_request_level_error(&errors::upstream(
        500,
        &json!({ "code": 5900000 })
    )));
    assert!(!is_request_level_error(&errors::upstream(
        200,
        &json!({ "code": 4011 })
    )));
    assert!(!is_request_level_error(&errors::upstream(
        403,
        &json!({ "code": 4011, "message": "access_rejected [U002]" })
    )));
    assert!(!is_request_level_error(&errors::upstream(
        200,
        &json!({ "code": 4008 })
    )));
    assert!(!is_request_level_error(&errors::expired()));
    assert!(!is_request_level_error(&errors::upstream(502, &Value::Null)));
}

#[test]
fn orders_solo_agent_first_for_v5_routes() {
    let make = |f: &str| Route {
        config_name: "glm-5.3".into(),
        function: f.into(),
        model_name: None,
        max_tokens: None,
        max_window: None,
        supports_images: Some(true),
        reasoning: vec![],
        ide_client: false,
    };
    let ordered = order_v5_routes(&[make("chat_v3"), make("solo_agent"), make("solo_work_lite")]);
    let names: Vec<&str> = ordered.iter().map(|r| r.function.as_str()).collect();
    assert_eq!(names, vec!["solo_agent", "chat_v3", "solo_work_lite"]);

    let with_tools = order_v5_routes_for(&[make("chat_v3")], true);
    let tool_names: Vec<&str> = with_tools.iter().map(|r| r.function.as_str()).collect();
    assert_eq!(tool_names, vec!["solo_agent", "chat_v3"]);
}

#[test]
fn v5_endpoint_not_found_distinguishes_http_404_from_route_codes() {
    assert!(is_v5_endpoint_not_found(404, &Value::Null));
    assert!(is_v5_endpoint_not_found(
        404,
        &json!({ "message": "not found" })
    ));
    assert!(!is_v5_endpoint_not_found(404, &json!({ "code": 4001 })));
    assert!(!is_v5_endpoint_not_found(404, &json!({ "code": 4023 })));
    assert!(!is_v5_endpoint_not_found(500, &json!({ "code": 5900000 })));
    assert!(!is_v5_endpoint_not_found(403, &json!({ "code": 4011 })));
}

#[test]
fn v5_only_falls_back_on_skipped_endpoint_not_found_or_403_access_rejected_to_v3() {
    assert!(matches!(
        resolve_v5_attempt(ChannelAttempt::Handled(Ok(()))),
        V5Next::Return(Ok(()))
    ));
    assert!(matches!(
        resolve_v5_attempt(ChannelAttempt::Skipped),
        V5Next::Fallback(None)
    ));
    match resolve_v5_attempt(ChannelAttempt::EndpointNotFound(errors::upstream(
        404,
        &Value::Null,
    ))) {
        V5Next::Fallback(Some(err)) => assert_eq!(err.status, Some(404)),
        _ => panic!("expected Fallback(Some(404))"),
    }
    // 仅首帧前 403 trae_access_rejected 允许受控回退一次 agent_v3（严禁落入 legacy）。
    let access_rejected = errors::upstream_on(
        "v5",
        403,
        &json!({ "code": 4011, "message": "access_rejected [U002]" }),
    );
    match resolve_v5_attempt(ChannelAttempt::PreStreamError {
        error: access_rejected,
        request_level: false,
    }) {
        V5Next::FallbackV3Only(err) => {
            assert_eq!(err.status, Some(403));
            assert_eq!(err.code.as_deref(), Some("trae_access_rejected"));
            assert_eq!(err.upstream_code, Some(4011));
        }
        _ => panic!("expected FallbackV3Only for 403 trae_access_rejected"),
    }
    // 首帧后 403 trae_access_rejected 绝不回退。
    let post_head_403 = errors::upstream_on(
        "v5",
        403,
        &json!({ "code": 4011, "message": "access_rejected [U002]" }),
    );
    assert!(matches!(
        resolve_v5_attempt(ChannelAttempt::Handled(Err(post_head_403))),
        V5Next::Return(Err(_))
    ));
    // 其余错误（429/401/4008/413/500/transport 等）绝不回退 v3 或 legacy。
    let cases = [
        (
            errors::upstream(500, &json!({ "code": 5900000 })),
            Some(500),
            Some(5900000),
            None,
        ),
        (
            errors::upstream(200, &json!({ "code": 4011 })),
            Some(429),
            Some(4011),
            Some("trae_rate_limited"),
        ),
        (
            errors::upstream(200, &json!({ "code": 4008 })),
            Some(429),
            Some(4008),
            Some("trae_plan_limit"),
        ),
        (
            errors::expired(),
            Some(401),
            Some(1001),
            Some("trae_session_expired"),
        ),
        (
            errors::compaction_required(),
            Some(413),
            None,
            Some("trae_compaction_required"),
        ),
        (
            errors::transport(Error::http(502, "connect")),
            Some(502),
            None,
            Some("trae_transport"),
        ),
        (
            errors::transport(Error::http(504, "timeout").with_code("timeout")),
            Some(504),
            None,
            Some("timeout"),
        ),
        (
            Error::http(502, "interrupted").with_code("trae_missing_terminal"),
            Some(502),
            None,
            Some("trae_missing_terminal"),
        ),
        (
            errors::upstream(200, &json!({ "code": 4026 })),
            Some(413),
            Some(4026),
            Some("trae_input_too_large"),
        ),
    ];
    for (input, status, upstream_code, code) in cases {
        match resolve_v5_attempt(ChannelAttempt::PreStreamError {
            error: input,
            request_level: false,
        }) {
            V5Next::Return(Err(err)) => {
                assert_eq!(err.status, status);
                if upstream_code.is_some() {
                    assert_eq!(err.upstream_code, upstream_code);
                }
                if code.is_some() {
                    assert_eq!(err.code.as_deref(), code);
                }
            }
            _ => panic!("expected Return(Err) without fallback"),
        }
    }
}

#[test]
fn inline_image_upload_errors_never_fallback_to_legacy() {
    let aborted = Error::http(499, "cancel").with_code("aborted");
    assert_eq!(
        decide_upload_error(&aborted, true, false, false),
        UploadErrorAction::ReturnError
    );
    let upload_4011 = errors::upload_apply_failed(403, &json!({ "code": 4011 }));
    assert_eq!(
        decide_upload_error(&upload_4011, true, false, false),
        UploadErrorAction::ReturnError
    );
    let timed_out = Error::http(504, "timeout").with_code("timeout");
    assert_eq!(
        decide_upload_error(&timed_out, false, false, false),
        UploadErrorAction::ReturnError
    );

    let expired = errors::expired();
    assert_eq!(
        decide_upload_error(&expired, true, false, false),
        UploadErrorAction::FallbackShape
    );
    assert_eq!(
        decide_upload_error(&expired, true, true, false),
        UploadErrorAction::RefreshToken
    );
    assert_eq!(
        decide_upload_error(&expired, false, false, false),
        UploadErrorAction::RefreshToken
    );
    assert_eq!(
        decide_upload_error(&expired, false, false, true),
        UploadErrorAction::ReturnError
    );
    let device_20401 = errors::upload_apply_failed(403, &json!({ "code": 20401 }));
    assert_eq!(
        decide_upload_error(&device_20401, true, false, false),
        UploadErrorAction::FallbackShape
    );
    assert_eq!(
        decide_upload_error(&device_20401, false, false, false),
        UploadErrorAction::ReturnError
    );

    let mut record = json!({ "secret": { "uid": "u1" } });
    let mut renewed = false;
    let mut cache = None;
    let err = run_image_upload_loop(
        &mut record,
        &mut renewed,
        &[],
        &mut cache,
        |secret, _| Ok((secret.clone(), None)),
        |_, _| Err(errors::upload_apply_failed(403, &json!({ "code": 4011 }))),
        |_| panic!("must not save rejected"),
        |_| panic!("must not refresh"),
    )
    .unwrap_err();
    assert_eq!(err.code.as_deref(), Some("trae_image_upload_failed"));
    assert_eq!(err.upstream_code, Some(4011));
    assert!(cache.is_none());

    let mut rejected = false;
    let mut calls = 0usize;
    let res = run_image_upload_loop(
        &mut record,
        &mut renewed,
        &[],
        &mut cache,
        |secret, shape_fallback_used| {
            let derived = (!shape_fallback_used).then(|| json!({ "derived": true }));
            Ok((secret.clone(), derived))
        },
        |active, _| {
            calls += 1;
            if active["derived"] == json!(true) {
                Err(errors::expired())
            } else {
                Ok(HashMap::from([("h1".to_string(), "img_1".to_string())]))
            }
        },
        |_| rejected = true,
        |_| panic!("must not refresh after shape fallback succeeds"),
    )
    .expect("fallback retry succeeds");
    assert!(rejected);
    assert_eq!(calls, 2);
    assert!(!renewed);
    assert_eq!(res.unwrap().get("h1").map(String::as_str), Some("img_1"));
}
