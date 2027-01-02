use super::*;
use base64::{engine::general_purpose::STANDARD, Engine};

fn make_route(cfg: &str, func: &str, max_window: Option<i64>) -> Route {
    Route {
        config_name: cfg.into(),
        function: func.into(),
        model_name: None,
        max_tokens: Some(16_000),
        max_window,
        supports_images: Some(true),
        reasoning: vec!["low".into(), "high".into(), "extra_high".into()],
        ide_client: false,
    }
}

fn make_secret(tok: &str) -> Value {
    json!({
        "variant": "solo",
        "uid": "u-1",
        "deviceId": "123456789012345",
        "machineId": "a".repeat(64),
        "accessToken": tok,
    })
}

fn dummy_continuation() -> V5Continuation {
    V5Continuation {
        turn: json!({
            "user_message_id": "umid_orig",
            "conversation_id": "conv_orig",
            "agent_run_id": "arun_orig",
        }),
        turn_context: json!({ "todo_list": [] }),
        options: json!({ "reasoning_effort_level": "high" }),
        render_state: json!({}),
        biz_context: json!({ "window_type": "Agent" }),
        compaction_capabilities: json!({ "recovery": true }),
        after_compaction: false,
    }
}

fn sample_tools() -> Value {
    json!([
        {
            "type": "function",
            "function": {
                "name": "read_file",
                "description": "Read a file",
                "parameters": { "type": "object", "properties": { "path": { "type": "string" } } }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "bash",
                "description": "Run command",
                "parameters": { "type": "object", "properties": { "command": { "type": "string" } } }
            }
        }
    ])
}

#[test]
fn resumes_tool_loop_preserving_turn_and_mapping_upstream_ids() {
    let route = make_route("deepseek-v4.1-flash", "solo_agent", None);
    let secret = make_secret("tok-1");

    let turn1 = Prepared::new(
        json!({
            "messages": [
                { "role": "system", "content": "Be helpful." },
                { "role": "user", "content": "Read a.rs and run git status" }
            ],
            "tools": sample_tools()
        }),
        "sess-1",
    )
    .unwrap();
    let offered1 = agent_v3::offered_tools(turn1.tools(), turn1.tool_choice());
    let declared1 = declared_tool_set(&turn1);
    let fp1 = SessionFingerprint::compute(&turn1, &secret, &route, &offered1, &declared1);
    let state1 = fp1.into_state(
        "ctx_1".into(),
        vec!["h1".into(), "h2".into()],
        dummy_continuation(),
        vec![
            PendingCall {
                client_id: "client_c1".into(),
                upstream_id: "up_c1".into(),
            },
            PendingCall {
                client_id: "client_c2".into(),
                upstream_id: "up_c2".into(),
            },
        ],
        false,
    );

    // 客户端回传 assistant（附带 reasoning_content 与前后空白）+ 两条 tool 结果。
    let turn2 = Prepared::new(
        json!({
            "messages": [
                { "role": "system", "content": "  Be helpful.  " },
                { "role": "user", "content": "Read a.rs and run git status" },
                {
                    "role": "assistant",
                    "reasoning_content": "先读再执行",
                    "content": "  好，马上处理  ",
                    "tool_calls": [
                        {
                            "id": "client_c1",
                            "type": "function",
                            "function": { "name": "read_file", "arguments": "{\"path\":\"a.rs\"}" }
                        },
                        {
                            "id": "client_c2",
                            "type": "function",
                            "function": { "name": "bash", "arguments": "{\"command\":\"git status\"}" }
                        }
                    ]
                },
                { "role": "tool", "tool_call_id": "client_c2", "content": "clean" },
                { "role": "tool", "tool_call_id": "client_c1", "content": "fn main() {}" }
            ],
            "tools": sample_tools()
        }),
        "sess-1",
    )
    .unwrap();

    let resumed = plan_resume(&state1, &turn2, &secret, &route, &HashMap::new(), || {
        panic!("工具循环续接不得生成新 turn ID")
    })
    .unwrap()
    .expect("应命中路径 A 工具循环续接");

    assert_eq!(resumed.mode, ResumeMode::ToolLoop);
    assert_eq!(resumed.user_message_id, "umid_orig");
    assert_eq!(resumed.body["context_id"], json!("ctx_1"));
    assert_eq!(resumed.body["history_id_list"], json!(["h1", "h2"]));
    assert_eq!(resumed.body["turn"]["conversation_id"], json!("conv_orig"));
    assert_eq!(resumed.body["turn"]["user_message_id"], json!("umid_orig"));
    assert_eq!(resumed.body["turn"]["agent_run_id"], json!("arun_orig"));

    let results = resumed.body["input"]["tool_results"]["results"]
        .as_array()
        .unwrap();
    assert_eq!(results.len(), 2);
    assert_eq!(results[0]["tool_call_id"], json!("up_c1"));
    assert_eq!(results[0]["tool_name"], json!("DeferExecuteTool"));
    assert_eq!(results[0]["status"], json!("success"));
    assert_eq!(results[0]["content"], json!("fn main() {}"));
    assert_eq!(results[0]["is_truncated"], json!(false));
    assert_eq!(results[1]["tool_call_id"], json!("up_c2"));
    assert_eq!(results[1]["content"], json!("clean"));
}

#[test]
fn skips_tool_loop_resume_when_tool_result_has_image_or_missing_call() {
    let route = make_route("deepseek-v4.1-flash", "solo_agent", None);
    let secret = make_secret("tok-1");
    let turn1 = Prepared::new(
        json!({
            "messages": [{ "role": "user", "content": "take screenshot" }],
            "tools": sample_tools()
        }),
        "sess-1",
    )
    .unwrap();
    let offered1 = agent_v3::offered_tools(turn1.tools(), turn1.tool_choice());
    let declared1 = declared_tool_set(&turn1);
    let state1 = SessionFingerprint::compute(&turn1, &secret, &route, &offered1, &declared1)
        .into_state(
            "ctx_1".into(),
            vec!["h1".into()],
            dummy_continuation(),
            vec![PendingCall {
                client_id: "c1".into(),
                upstream_id: "u1".into(),
            }],
            false,
        );

    let png_b64 = STANDARD.encode([0x89, b'P', b'N', b'G', 1, 2, 3, 4]);
    let with_img = Prepared::new(
        json!({
            "messages": [
                { "role": "user", "content": "take screenshot" },
                {
                    "role": "assistant",
                    "tool_calls": [{
                        "id": "c1",
                        "type": "function",
                        "function": { "name": "bash", "arguments": "{}" }
                    }]
                },
                {
                    "role": "tool",
                    "tool_call_id": "c1",
                    "content": [
                        { "type": "text", "text": "screenshot" },
                        { "type": "image_url", "image_url": { "url": format!("data:image/png;base64,{png_b64}") } }
                    ]
                }
            ],
            "tools": sample_tools()
        }),
        "sess-1",
    )
    .unwrap();
    assert!(plan_resume(&state1, &with_img, &secret, &route, &HashMap::new(), || {
        Ok(("n1".into(), "r1".into()))
    })
    .unwrap()
    .is_none());
}

#[test]
fn resumes_user_followup_with_fresh_turn_ids_and_uploaded_images() {
    let route = make_route("deepseek-v4.1-flash", "solo_agent", None);
    let secret = make_secret("tok-1");
    let turn1 = Prepared::new(
        json!({
            "messages": [
                { "role": "system", "content": "You are terse." },
                { "role": "user", "content": "Hi" }
            ]
        }),
        "sess-u",
    )
    .unwrap();
    let fp1 = SessionFingerprint::compute(&turn1, &secret, &route, &[], &HashSet::new());
    let state1 = fp1.into_state(
        "ctx_u".into(),
        vec!["h1".into()],
        dummy_continuation(),
        vec![],
        true,
    );

    let img_bytes = vec![0x89, b'P', b'N', b'G', 9, 8, 7, 6];
    let img_sha = util::digest(&img_bytes);
    let data_url = format!("data:image/png;base64,{}", STANDARD.encode(&img_bytes));
    let mut uploaded = HashMap::new();
    uploaded.insert(img_sha, "img_uploaded_42".to_string());

    let turn2 = Prepared::new(
        json!({
            "messages": [
                { "role": "system", "content": "You are terse." },
                { "role": "user", "content": "Hi" },
                { "role": "assistant", "reasoning_content": "say hi", "content": "Hello!" },
                {
                    "role": "user",
                    "content": [
                        { "type": "text", "text": "Look at this" },
                        { "type": "image_url", "image_url": { "url": data_url } }
                    ]
                }
            ]
        }),
        "sess-u",
    )
    .unwrap();

    let resumed = plan_resume(&state1, &turn2, &secret, &route, &uploaded, || {
        Ok(("umid_new_2".into(), "arun_new_2".into()))
    })
    .unwrap()
    .expect("应命中路径 B 多轮 user 续聊");

    assert_eq!(resumed.mode, ResumeMode::UserFollowUp);
    assert_eq!(resumed.user_message_id, "umid_new_2");
    assert_eq!(resumed.body["turn"]["conversation_id"], json!("conv_orig"));
    assert_eq!(resumed.body["turn"]["user_message_id"], json!("umid_new_2"));
    assert_eq!(resumed.body["turn"]["agent_run_id"], json!("arun_new_2"));
    let msgs = resumed.body["input"]["user_message"]["messages"]
        .as_array()
        .unwrap();
    assert_eq!(msgs.len(), 2);
    assert!(msgs[0]["text_content"]
        .as_str()
        .unwrap()
        .contains("Look at this"));
    assert_eq!(msgs[1], json!({ "type": "image", "image_id": "img_uploaded_42" }));

    // 外链图片不得走续接。
    let external_img = Prepared::new(
        json!({
            "messages": [
                { "role": "system", "content": "You are terse." },
                { "role": "user", "content": "Hi" },
                { "role": "assistant", "content": "Hello!" },
                {
                    "role": "user",
                    "content": [
                        { "type": "text", "text": "Check url" },
                        { "type": "image_url", "image_url": { "url": "https://example.com/a.png" } }
                    ]
                }
            ]
        }),
        "sess-u",
    )
    .unwrap();
    assert!(plan_resume(&state1, &external_img, &secret, &route, &uploaded, || {
        Ok(("umid_new_3".into(), "arun_new_3".into()))
    })
    .unwrap()
    .is_none());
}

#[test]
fn rejects_resume_on_fingerprint_or_prefix_mismatch() {
    let route = make_route("deepseek-v4.1-flash", "solo_agent", None);
    let secret = make_secret("tok-1");
    let turn1 = Prepared::new(
        json!({
            "messages": [
                { "role": "system", "content": "Sys A" },
                { "role": "user", "content": "Q1" }
            ],
            "tools": sample_tools()
        }),
        "sess-m",
    )
    .unwrap();
    let offered1 = agent_v3::offered_tools(turn1.tools(), turn1.tool_choice());
    let declared1 = declared_tool_set(&turn1);
    let state1 = SessionFingerprint::compute(&turn1, &secret, &route, &offered1, &declared1)
        .into_state(
            "ctx_m".into(),
            vec!["h1".into()],
            dummy_continuation(),
            vec![],
            true,
        );

    let turn2 = Prepared::new(
        json!({
            "messages": [
                { "role": "system", "content": "Sys A" },
                { "role": "user", "content": "Q1" },
                { "role": "assistant", "content": "A1" },
                { "role": "user", "content": "Q2" }
            ],
            "tools": sample_tools()
        }),
        "sess-m",
    )
    .unwrap();

    // 1. 账号/令牌变化 -> 失配
    assert!(plan_resume(&state1, &turn2, &make_secret("tok-2"), &route, &HashMap::new(), || {
        Ok(("u".into(), "r".into()))
    })
    .unwrap()
    .is_none());

    // 2. 路由档位（max / function / model）变化 -> 失配
    let max_route = make_route("deepseek-v4.1-flash", "solo_agent", Some(1_000_000));
    assert!(plan_resume(&state1, &turn2, &secret, &max_route, &HashMap::new(), || {
        Ok(("u".into(), "r".into()))
    })
    .unwrap()
    .is_none());

    // 3. system prompt 变化 -> 失配
    let sys_changed = Prepared::new(
        json!({
            "messages": [
                { "role": "system", "content": "Sys B" },
                { "role": "user", "content": "Q1" },
                { "role": "assistant", "content": "A1" },
                { "role": "user", "content": "Q2" }
            ],
            "tools": sample_tools()
        }),
        "sess-m",
    )
    .unwrap();
    assert!(plan_resume(&state1, &sys_changed, &secret, &route, &HashMap::new(), || {
        Ok(("u".into(), "r".into()))
    })
    .unwrap()
    .is_none());

    // 4. 工具清单变化 -> 失配
    let tools_changed = Prepared::new(
        json!({
            "messages": [
                { "role": "system", "content": "Sys A" },
                { "role": "user", "content": "Q1" },
                { "role": "assistant", "content": "A1" },
                { "role": "user", "content": "Q2" }
            ]
        }),
        "sess-m",
    )
    .unwrap();
    assert!(plan_resume(&state1, &tools_changed, &secret, &route, &HashMap::new(), || {
        Ok(("u".into(), "r".into()))
    })
    .unwrap()
    .is_none());

    // 5. 历史前缀消息被篡改 -> 失配
    let prefix_changed = Prepared::new(
        json!({
            "messages": [
                { "role": "system", "content": "Sys A" },
                { "role": "user", "content": "Q1-edited" },
                { "role": "assistant", "content": "A1" },
                { "role": "user", "content": "Q2" }
            ],
            "tools": sample_tools()
        }),
        "sess-m",
    )
    .unwrap();
    assert!(plan_resume(&state1, &prefix_changed, &secret, &route, &HashMap::new(), || {
        Ok(("u".into(), "r".into()))
    })
    .unwrap()
    .is_none());

    // 6. can_continue_user == false -> 失配
    let mut blocked = state1.clone();
    blocked.can_continue_user = false;
    assert!(plan_resume(&blocked, &turn2, &secret, &route, &HashMap::new(), || {
        Ok(("u".into(), "r".into()))
    })
    .unwrap()
    .is_none());
}
