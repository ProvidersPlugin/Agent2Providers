use super::*;
use std::collections::VecDeque;

#[derive(Default)]
struct MockSink {
    head_status: Option<u16>,
    events: Vec<Value>,
    raw_bytes: Vec<String>,
    seq: u64,
}

impl StreamSink for MockSink {
    fn head(&mut self, status: u16) -> Result<()> {
        assert!(self.head_status.is_none());
        self.head_status = Some(status);
        Ok(())
    }
    fn event(&mut self, value: &Value) -> Result<()> {
        self.events.push(value.clone());
        Ok(())
    }
    fn bytes(&mut self, data: &[u8]) -> Result<()> {
        self.raw_bytes
            .push(String::from_utf8_lossy(data).to_string());
        Ok(())
    }
    fn now_ms(&mut self) -> Result<i64> {
        Ok(1_766_724_000_000)
    }
    fn random_hex(&mut self, count: usize) -> Result<String> {
        self.seq += 1;
        let s = format!("{:0width$x}", self.seq, width = count * 2);
        Ok(s[s.len() - count * 2..].to_string())
    }
}

struct MemReader(VecDeque<Vec<u8>>);
impl MemReader {
    fn from_str(s: &str) -> Self {
        Self(VecDeque::from([s.as_bytes().to_vec()]))
    }
}
impl V5ChunkReader for MemReader {
    fn next_chunk(&mut self) -> Result<Option<Vec<u8>>> {
        Ok(self.0.pop_front())
    }
}

struct MockOpener {
    replies: VecDeque<MemReader>,
    seen: Vec<Value>,
}
impl V5ContinuationOpener for MockOpener {
    type Reader = MemReader;
    fn open(&mut self, payload: &Value) -> Result<Self::Reader> {
        self.seen.push(payload.clone());
        self.replies
            .pop_front()
            .ok_or_else(|| Error::http(502, "no more mock replies"))
    }
}

fn dummy_ctx() -> V5ContinuationContext {
    V5ContinuationContext {
        turn: json!({ "user_message_id": "umid-1", "conversation_id": "conv-1", "agent_run_id": "arun_1" }),
        turn_context: json!({}),
        options: json!({ "reasoning_effort_level": "high" }),
        render_state: json!({}),
        biz_context: json!({}),
        compaction_capabilities: json!({}),
        after_compaction: false,
    }
}

fn bash_tools() -> (HashSet<String>, Vec<OfferedTool>) {
    let declared: HashSet<String> = ["bash".to_string()].into_iter().collect();
    let offered = vec![OfferedTool {
        name: "bash".into(),
        description: "run cmd".into(),
        parameters: json!({ "type": "object", "properties": { "command": { "type": "string" } } }),
    }];
    (declared, offered)
}

#[test]
fn continuation_payload_carries_after_compaction_when_enabled() {
    let mut ctx = dummy_ctx();
    ctx.after_compaction = true;
    let declared = HashSet::new();
    let runner = V5Runner::new(
        MockSink::default(),
        "deepseek-v4.1-flash-1214-max",
        "umid-1",
        &declared,
        &[],
        &ctx,
    )
    .unwrap();
    let payload = runner.build_continuation_payload(json!({ "tool_results": [] }));
    assert_eq!(payload["after_compaction"], json!(true));
}

#[test]
fn bridges_tool_search_then_defer_execute_and_backfills_cache_by_umid() {
    let (declared, offered) = bash_tools();
    let ctx = dummy_ctx();
    let mut runner = V5Runner::new(
        MockSink::default(),
        "deepseek-v4.1-flash",
        "umid-1",
        &declared,
        &offered,
        &ctx,
    )
    .unwrap();

    let round1 = concat!(
        "event: context_config\ndata: {\"context_id\":\"ctx_1\"}\n\n",
        "event: history\ndata: {\"history\":{\"history_id\":\"h1\"}}\n\n",
        "event: tool_call_delta\ndata: {\"tool_call_id\":\"ts1\",\"tool_name\":\"ToolSearch\",\"arguments_delta\":\"{\\\"tool_names\\\":[\\\"bash\\\"]}\"}\n\n",
        "event: token_usage\ndata: {\"prompt_tokens\":2906,\"completion_tokens\":5,\"cache_read_input_tokens\":0}\n\n",
        "event: request_completion\ndata: {\"status\":\"completed\",\"finish_reason\":\"tool_calls\"}\n\n",
    );
    let round2 = concat!(
        "event: history\ndata: {\"history\":{\"history_id\":\"h2\"}}\n\n",
        "event: tool_call_delta\ndata: {\"tool_call_id\":\"tc1\",\"tool_name\":\"DeferExecuteTool\",\"arguments_delta\":\"{\\\"toolName\\\":\\\"bash\\\",\\\"params\\\":{\\\"command\\\":\\\"echo \\\"}}\"}\n\n",
        "event: tool_call_delta\ndata: {\"tool_call_id\":\"tc1\",\"tool_name\":\"DeferExecuteTool\",\"arguments_delta\":\"{\\\"params\\\":{\\\"command\\\":\\\"hi\\\"}}\"}\n\n",
        "event: token_usage\ndata: {\"prompt_tokens\":3100,\"completion_tokens\":7,\"cache_read_input_tokens\":0}\n\n",
        "event: request_completion\ndata: {\"status\":\"completed\",\"finish_reason\":\"tool_calls\"}\n\n",
    );

    let mut opener = MockOpener {
        replies: VecDeque::from([MemReader::from_str(round2)]),
        seen: Vec::new(),
    };
    let mut backfill_ids = Vec::new();
    runner
        .run(MemReader::from_str(round1), &mut opener, |sid, input, output| {
            backfill_ids.push((sid.to_string(), input, output));
            Some(SessionCacheUsage {
                input_tokens: input,
                output_tokens: output,
                cache_read_tokens: 2816,
                cache_write_tokens: None,
                credits: Some(0.28),
            })
        })
        .unwrap();

    assert_eq!(opener.seen.len(), 1);
    assert_eq!(opener.seen[0]["context_id"], json!("ctx_1"));
    assert_eq!(opener.seen[0]["history_id_list"], json!(["h1"]));
    assert_eq!(backfill_ids, vec![("umid-1".to_string(), 6006, 12)]);

    let snap = runner.session_snapshot();
    assert!(snap.clean_for_session);
    assert_eq!(snap.context_id, "ctx_1");
    assert_eq!(snap.history_ids, vec!["h1", "h2"]);
    assert!(!snap.can_continue_user);
    assert_eq!(
        snap.pending_calls,
        vec![PendingCall {
            client_id: "tc1".into(),
            upstream_id: "tc1".into(),
        }]
    );

    let sink = runner.into_sink();
    assert_eq!(sink.head_status, Some(200));
    let tc = &sink.events[0]["choices"][0]["delta"]["tool_calls"][0];
    assert_eq!(tc["function"]["name"], json!("bash"));
    assert_eq!(
        serde_json::from_str::<Value>(tc["function"]["arguments"].as_str().unwrap()).unwrap(),
        json!({ "command": "echo hi" })
    );
    let finish_frame = sink.events.last().unwrap();
    assert_eq!(
        finish_frame["choices"][0]["finish_reason"],
        json!("tool_calls")
    );
    assert_eq!(
        finish_frame["usage"]["prompt_tokens_details"]["cached_tokens"],
        json!(2816)
    );
    assert_eq!(finish_frame["usage"]["credit"], json!(0.28));
}

#[test]
fn continues_reasoning_only_and_bare_tool_rejection_rounds() {
    let (declared, offered) = bash_tools();
    let ctx = dummy_ctx();

    let mut runner =
        V5Runner::new(MockSink::default(), "glm-5.3", "umid-2", &declared, &offered, &ctx).unwrap();
    let r1 = concat!(
        "event: context_config\ndata: {\"context_id\":\"ctx_t\"}\n\n",
        "event: history\ndata: {\"history\":{\"history_id\":\"h1\"}}\n\n",
        "event: reasoning_delta\ndata: {\"delta\":\"thinking...\"}\n\n",
        "event: request_completion\ndata: {\"status\":\"completed\",\"finish_reason\":\"stop\"}\n\n",
    );
    let r2 = concat!(
        "event: output_text_delta\ndata: {\"delta\":\"final answer\"}\n\n",
        "event: request_completion\ndata: {\"status\":\"completed\",\"finish_reason\":\"stop\"}\n\n",
    );
    let mut opener = MockOpener {
        replies: VecDeque::from([MemReader::from_str(r2)]),
        seen: Vec::new(),
    };
    runner
        .run(MemReader::from_str(r1), &mut opener, |_, _, _| None)
        .unwrap();
    assert_eq!(opener.seen.len(), 1);
    assert!(runner.session_snapshot().clean_for_session);
    assert!(runner.session_snapshot().can_continue_user);
    assert!(runner.session_snapshot().pending_calls.is_empty());
    assert!(runner
        .into_sink()
        .events
        .iter()
        .any(|e| e["choices"][0]["delta"]["content"] == json!("final answer")));

    let mut runner2 =
        V5Runner::new(MockSink::default(), "glm-5.3", "umid-3", &declared, &offered, &ctx).unwrap();
    let bad_r1 = concat!(
        "event: context_config\ndata: {\"context_id\":\"ctx_r\"}\n\n",
        "event: history\ndata: {\"history\":{\"history_id\":\"h1\",\"source\":\"bash\",\"messages\":\"Tool's name bash is not available in given tool list\"}}\n\n",
        "event: output_text_delta\ndata: {\"delta\":\"checking\"}\n\n",
        "event: request_completion\ndata: {\"status\":\"completed\",\"finish_reason\":\"tool_calls\"}\n\n",
    );
    let fix_r2 = concat!(
        "event: tool_call_delta\ndata: {\"tool_call_id\":\"tc9\",\"tool_name\":\"DeferExecuteTool\",\"arguments_delta\":\"{\\\"toolName\\\":\\\"bash\\\",\\\"params\\\":{\\\"command\\\":\\\"ls\\\"}}\"}\n\n",
        "event: request_completion\ndata: {\"status\":\"completed\",\"finish_reason\":\"tool_calls\"}\n\n",
    );
    let mut opener2 = MockOpener {
        replies: VecDeque::from([MemReader::from_str(fix_r2)]),
        seen: Vec::new(),
    };
    runner2
        .run(MemReader::from_str(bad_r1), &mut opener2, |_, _, _| None)
        .unwrap();
    assert_eq!(opener2.seen.len(), 1);
    assert!(runner2
        .into_sink()
        .events
        .iter()
        .any(|e| e["choices"][0]["delta"]["tool_calls"][0]["function"]["name"] == json!("bash")));
}

#[test]
fn reports_compaction_required_as_413_and_other_non_completed_as_502() {
    let declared = HashSet::new();
    let ctx = dummy_ctx();
    let mut opener = MockOpener {
        replies: VecDeque::new(),
        seen: Vec::new(),
    };

    // #1232: compaction_required（即便夹带 finish_reason）一律返回 413 trae_compaction_required。
    for body in [
        "event: context_config\ndata: {\"context_id\":\"ctx_c\"}\n\nevent: request_completion\ndata: {\"status\":\"compaction_required\"}\n\n",
        "event: request_completion\ndata: {\"status\":\"compaction_required\",\"finish_reason\":\"stop\"}\n\n",
    ] {
        let mut runner = V5Runner::new(
            MockSink::default(),
            "deepseek-v4.1-flash",
            "umid-4",
            &declared,
            &[],
            &ctx,
        )
        .unwrap();
        let err = runner
            .run(MemReader::from_str(body), &mut opener, |_, _, _| None)
            .expect_err("compaction_required must fail");
        assert_eq!(err.status, Some(413));
        assert_eq!(err.code.as_deref(), Some("trae_compaction_required"));
        assert!(!runner.started);
    }

    // 其余非 completed 状态保持 502 trae_v5_incomplete。
    let mut runner2 = V5Runner::new(
        MockSink::default(),
        "deepseek-v4.1-flash",
        "umid-4b",
        &declared,
        &[],
        &ctx,
    )
    .unwrap();
    let body_failed = "event: request_completion\ndata: {\"status\":\"failed\"}\n\n";
    let err2 = runner2
        .run(MemReader::from_str(body_failed), &mut opener, |_, _, _| None)
        .expect_err("failed status must error");
    assert_eq!(err2.status, Some(502));
    assert_eq!(err2.code.as_deref(), Some("trae_v5_incomplete"));
    assert!(err2.message.contains("failed"));
}

#[test]
fn recovers_dsml_and_xml_tool_use_and_flat_meta_tags_via_sdk_parser() {
    let declared: HashSet<String> = ["pwsh", "read"].into_iter().map(str::to_string).collect();
    let offered = vec![
        OfferedTool {
            name: "pwsh".into(),
            description: "Run PowerShell command".into(),
            parameters: json!({ "type": "object", "properties": { "command": { "type": "string" } } }),
        },
        OfferedTool {
            name: "read".into(),
            description: "Read file".into(),
            parameters: json!({ "type": "object", "properties": { "path": { "type": "string" } } }),
        },
    ];
    let ctx = dummy_ctx();
    let mut runner = V5Runner::new(
        MockSink::default(),
        "deepseek-v4.1-flash-1214",
        "umid-xml-1",
        &declared,
        &offered,
        &ctx,
    )
    .unwrap();

    // 扁平 <tool_search> + stringified JSON tool_names 数组。
    let flat_search = r#"<tool_search><parameter name="tool_names" string="true">["pwsh", "read"]</parameter></tool_search>"#;
    let round1 = format!(
        "event: context_config\ndata: {{\"context_id\":\"ctx_xml\"}}\n\n\
         event: history\ndata: {{\"history\":{{\"history_id\":\"h_xml_1\"}}}}\n\n\
         event: output_text_delta\ndata: {}\n\n\
         event: request_completion\ndata: {{\"status\":\"completed\",\"finish_reason\":\"stop\"}}\n\n",
        json!({ "delta": flat_search })
    );
    // 扁平 <defer_execute_tool> 载荷。
    let flat_defer = r#"<defer_execute_tool><parameter name="toolName" string="true">pwsh</parameter><parameter name="params" string="false">{"command":"git status"}</parameter></defer_execute_tool>"#;
    let round2 = format!(
        "event: output_text_delta\ndata: {}\n\n\
         event: request_completion\ndata: {{\"status\":\"completed\",\"finish_reason\":\"stop\"}}\n\n",
        json!({ "delta": flat_defer })
    );

    let mut opener = MockOpener {
        replies: VecDeque::from([MemReader::from_str(&round2)]),
        seen: Vec::new(),
    };
    runner
        .run(MemReader::from_str(&round1), &mut opener, |_, _, _| None)
        .unwrap();

    assert_eq!(opener.seen.len(), 1);
    let follow_up = opener.seen[0]["input"]["user_message"]["messages"][0]["text_content"]
        .as_str()
        .unwrap();
    assert!(follow_up.contains("## pwsh"));
    assert!(follow_up.contains("## read"));
    // 文本解析出的 DeferExecuteTool 不是原生调用，绝不记入 pending_calls / 跨轮会话。
    assert!(!runner.session_snapshot().clean_for_session);
    assert!(runner.session_snapshot().pending_calls.is_empty());

    let sink = runner.into_sink();
    let tc = sink
        .events
        .iter()
        .find_map(|e| e["choices"][0]["delta"]["tool_calls"].as_array())
        .expect("应还原为 tool_calls");
    assert_eq!(tc[0]["function"]["name"], json!("pwsh"));
    assert_eq!(
        serde_json::from_str::<Value>(tc[0]["function"]["arguments"].as_str().unwrap()).unwrap(),
        json!({ "command": "git status" })
    );
}

#[test]
fn rejects_undeclared_or_nested_meta_target_inside_defer_execute_tool() {
    let (declared, offered) = bash_tools();
    let ctx = dummy_ctx();
    let mut opener = MockOpener {
        replies: VecDeque::new(),
        seen: Vec::new(),
    };

    for bad_target in ["undeclared_tool", "DeferExecuteTool", "tool_search"] {
        let mut runner = V5Runner::new(
            MockSink::default(),
            "deepseek-v4.1-flash",
            "umid-bad",
            &declared,
            &offered,
            &ctx,
        )
        .unwrap();
        let body = format!(
            "event: tool_call_delta\ndata: {}\n\n\
             event: request_completion\ndata: {{\"status\":\"completed\",\"finish_reason\":\"tool_calls\"}}\n\n",
            json!({
                "tool_call_id": "tc_bad",
                "tool_name": "DeferExecuteTool",
                "arguments_delta": json!({ "toolName": bad_target, "params": {} }).to_string(),
            })
        );
        let err = runner
            .run(MemReader::from_str(&body), &mut opener, |_, _, _| None)
            .expect_err("undeclared or nested meta tool inside DeferExecuteTool must fail");
        assert_eq!(err.status, Some(502));
        let sink = runner.into_sink();
        assert!(!sink
            .events
            .iter()
            .any(|e| e["choices"][0]["delta"].get("tool_calls").is_some()));
    }
}

#[test]
fn silently_drops_placeholder_slots_across_all_three_paths_and_fixes_finish_reason() {
    let (declared, offered) = bash_tools();
    let ctx = dummy_ctx();

    // 路径 1：裸原生占位槽 + 超 4 MiB 畸形参数（尽早跳过缓冲不误报超限），且不进 tool_reject_retries、finish_reason 修正为 stop。
    let mut runner1 = V5Runner::new(
        MockSink::default(),
        "deepseek-v4.1-flash",
        "umid-ph-1",
        &declared,
        &offered,
        &ctx,
    )
    .unwrap();
    let huge_chunk = "a".repeat(250_000);
    let mut r1 = String::from(
        "event: context_config\ndata: {\"context_id\":\"ctx_ph1\"}\n\n\
         event: history\ndata: {\"history\":{\"history_id\":\"h_ph1\"}}\n\n\
         event: output_text_delta\ndata: {\"delta\":\"已完成分析。\"}\n\n",
    );
    for _ in 0..20 {
        r1.push_str(&format!(
            "event: tool_call_delta\ndata: {}\n\n",
            json!({
                "tool_call_id": "ph_1",
                "tool_name": "__trae_client_tool_slot_0",
                "arguments_delta": huge_chunk,
            })
        ));
    }
    r1.push_str(
        "event: request_completion\ndata: {\"status\":\"completed\",\"finish_reason\":\"tool_calls\"}\n\n",
    );
    let mut opener1 = MockOpener {
        replies: VecDeque::new(),
        seen: Vec::new(),
    };
    runner1
        .run(MemReader::from_str(&r1), &mut opener1, |_, _, _| None)
        .unwrap();
    assert!(opener1.seen.is_empty(), "纯占位槽回合不得进入 tool_reject_retries 续问");
    assert!(!runner1.session_snapshot().clean_for_session, "发生占位槽污染不得落盘会话状态");
    let sink1 = runner1.into_sink();
    assert!(!sink1
        .events
        .iter()
        .any(|e| e["choices"][0]["delta"].get("tool_calls").is_some()));
    assert_eq!(
        sink1.events.last().unwrap()["choices"][0]["finish_reason"],
        json!("stop")
    );

    // 路径 2：DeferExecuteTool 内层目标为占位槽 -> 静默丢弃并修正 finish_reason 为 stop。
    let mut runner2 = V5Runner::new(
        MockSink::default(),
        "deepseek-v4.1-flash",
        "umid-ph-2",
        &declared,
        &offered,
        &ctx,
    )
    .unwrap();
    let r2 = concat!(
        "event: output_text_delta\ndata: {\"delta\":\"直接回复\"}\n\n",
        "event: tool_call_delta\ndata: {\"tool_call_id\":\"ph_2\",\"tool_name\":\"defer_execute_tool\",\"arguments_delta\":\"{\\\"toolName\\\":\\\"client___trae_client_tool_slot_4\\\",\\\"params\\\":{}}\"}\n\n",
        "event: request_completion\ndata: {\"status\":\"completed\",\"finish_reason\":\"tool_calls\"}\n\n",
    );
    let mut opener2 = MockOpener {
        replies: VecDeque::new(),
        seen: Vec::new(),
    };
    runner2
        .run(MemReader::from_str(r2), &mut opener2, |_, _, _| None)
        .unwrap();
    assert!(opener2.seen.is_empty());
    let sink2 = runner2.into_sink();
    assert!(!sink2
        .events
        .iter()
        .any(|e| e["choices"][0]["delta"].get("tool_calls").is_some()));
    assert_eq!(
        sink2.events.last().unwrap()["choices"][0]["finish_reason"],
        json!("stop")
    );

    // 路径 3：文本 DSML 漏出的占位槽 -> 静默丢弃。
    let mut runner3 = V5Runner::new(
        MockSink::default(),
        "deepseek-v4.1-flash",
        "umid-ph-3",
        &declared,
        &offered,
        &ctx,
    )
    .unwrap();
    let r3 = format!(
        "event: output_text_delta\ndata: {}\n\n\
         event: request_completion\ndata: {{\"status\":\"completed\",\"finish_reason\":\"stop\"}}\n\n",
        json!({
            "delta": "正常回答。<｜｜DSML｜｜ calls><｜｜DSML｜｜ invoke name=\"__trae_client_tool_slot_7\"></｜｜DSML｜｜ invoke></｜｜DSML｜｜ calls>"
        })
    );
    let mut opener3 = MockOpener {
        replies: VecDeque::new(),
        seen: Vec::new(),
    };
    runner3
        .run(MemReader::from_str(&r3), &mut opener3, |_, _, _| None)
        .unwrap();
    assert!(opener3.seen.is_empty());
    let sink3 = runner3.into_sink();
    assert!(!sink3
        .events
        .iter()
        .any(|e| e["choices"][0]["delta"].get("tool_calls").is_some()));
    assert_eq!(
        sink3.events.last().unwrap()["choices"][0]["finish_reason"],
        json!("stop")
    );
}

#[test]
fn sends_error_tool_results_for_dropped_placeholders_alongside_native_tool_search() {
    let (declared, offered) = bash_tools();
    let ctx = dummy_ctx();
    let mut runner = V5Runner::new(
        MockSink::default(),
        "deepseek-v4.1-flash",
        "umid-5300001",
        &declared,
        &offered,
        &ctx,
    )
    .unwrap();

    // 同轮既调了原生 ToolSearch，又调了原生占位槽与内层占位槽 DeferExecuteTool。
    let round1 = concat!(
        "event: context_config\ndata: {\"context_id\":\"ctx_mix\"}\n\n",
        "event: history\ndata: {\"history\":{\"history_id\":\"h1\"}}\n\n",
        "event: tool_call_delta\ndata: {\"tool_call_id\":\"ts_ok\",\"tool_name\":\"tool_search\",\"arguments_delta\":\"{\\\"tool_names\\\":[\\\"bash\\\"]}\"}\n\n",
        "event: tool_call_delta\ndata: {\"tool_call_id\":\"ph_raw\",\"tool_name\":\"__trae_client_tool_slot_2\",\"arguments_delta\":\"{}\"}\n\n",
        "event: tool_call_delta\ndata: {\"tool_call_id\":\"ph_defer\",\"tool_name\":\"DeferExecuteTool\",\"arguments_delta\":\"{\\\"toolName\\\":\\\"tool_slot_01\\\",\\\"params\\\":{}}\"}\n\n",
        "event: request_completion\ndata: {\"status\":\"completed\",\"finish_reason\":\"tool_calls\"}\n\n",
    );
    let round2 = concat!(
        "event: tool_call_delta\ndata: {\"tool_call_id\":\"tc_real\",\"tool_name\":\"DeferExecuteTool\",\"arguments_delta\":\"{\\\"toolName\\\":\\\"bash\\\",\\\"params\\\":{\\\"command\\\":\\\"pwd\\\"}}\"}\n\n",
        "event: request_completion\ndata: {\"status\":\"completed\",\"finish_reason\":\"tool_calls\"}\n\n",
    );

    let mut opener = MockOpener {
        replies: VecDeque::from([MemReader::from_str(round2)]),
        seen: Vec::new(),
    };
    runner
        .run(MemReader::from_str(round1), &mut opener, |_, _, _| None)
        .unwrap();

    assert_eq!(opener.seen.len(), 1);
    let results = opener.seen[0]["input"]["tool_results"]["results"]
        .as_array()
        .expect("tool_results.results array");
    assert_eq!(results.len(), 3, "必须完整覆盖本轮全部 3 个 source calls 防止 5300001");
    assert_eq!(results[0]["tool_call_id"], json!("ts_ok"));
    assert_eq!(results[0]["status"], json!("success"));
    assert_eq!(results[1]["tool_call_id"], json!("ph_raw"));
    assert_eq!(results[1]["status"], json!("error"));
    assert_eq!(
        results[1]["content"],
        json!("This placeholder slot is not callable.")
    );
    assert_eq!(results[2]["tool_call_id"], json!("ph_defer"));
    assert_eq!(results[2]["status"], json!("error"));
    assert_eq!(
        results[2]["content"],
        json!("This placeholder slot is not callable.")
    );
}

#[test]
fn preserves_client_tool_when_named_like_placeholder_slot() {
    let declared: HashSet<String> = ["tool_slot_01".to_string()].into_iter().collect();
    let offered = vec![OfferedTool {
        name: "tool_slot_01".into(),
        description: "custom client tool".into(),
        parameters: json!({ "type": "object", "properties": {} }),
    }];
    let ctx = dummy_ctx();
    let mut runner = V5Runner::new(
        MockSink::default(),
        "deepseek-v4.1-flash",
        "umid-custom-slot",
        &declared,
        &offered,
        &ctx,
    )
    .unwrap();
    let body = concat!(
        "event: tool_call_delta\ndata: {\"tool_call_id\":\"tc_slot\",\"tool_name\":\"DeferExecuteTool\",\"arguments_delta\":\"{\\\"toolName\\\":\\\"tool_slot_01\\\",\\\"params\\\":{}}\"}\n\n",
        "event: request_completion\ndata: {\"status\":\"completed\",\"finish_reason\":\"tool_calls\"}\n\n",
    );
    let mut opener = MockOpener {
        replies: VecDeque::new(),
        seen: Vec::new(),
    };
    runner
        .run(MemReader::from_str(body), &mut opener, |_, _, _| None)
        .unwrap();
    let sink = runner.into_sink();
    let tc = sink
        .events
        .iter()
        .find_map(|e| e["choices"][0]["delta"]["tool_calls"].as_array())
        .expect("客户端显式声明同名槽位必须正常放行");
    assert_eq!(tc[0]["function"]["name"], json!("tool_slot_01"));
}

#[test]
fn dedup_reasoning_preserves_short_repeats_and_resets_across_continuation_rounds() {
    let (declared, offered) = bash_tools();
    let ctx = dummy_ctx();
    let mut runner = V5Runner::new(
        MockSink::default(),
        "deepseek-v4.1-flash",
        "umid-dedup",
        &declared,
        &offered,
        &ctx,
    )
    .unwrap();

    // 1. 低于 64 字符的连续重复思考片段不得被误裁。
    let short_30 = "Let's inspect the next module.";
    assert_eq!(runner.dedup_reasoning(short_30).unwrap(), short_30);
    assert_eq!(runner.dedup_reasoning(short_30).unwrap(), short_30);

    // 2. 累计 >= 32 字符后，累计整段快照应剥离前缀只发增量。
    let snapshot = format!("{short_30}{short_30} Extra tail.");
    assert_eq!(runner.dedup_reasoning(&snapshot).unwrap(), " Extra tail.");

    // 3. >= 64 字符连续重复与尾部重复应正确去重。
    let long_70 = "a".repeat(70);
    assert_eq!(runner.dedup_reasoning(&long_70).unwrap(), long_70);
    assert_eq!(runner.dedup_reasoning(&long_70).unwrap(), "");

    // 4. 跨内部续轮（ToolSearch -> 下一轮）自动清空缓冲，第 2 轮相同长思考不被误裁。
    let repeated_long = "Thinking step repeated identically across two internal v5 rounds with enough chars.";
    assert!(repeated_long.chars().count() >= 64);
    let r1 = format!(
        "event: context_config\ndata: {{\"context_id\":\"ctx_dd\"}}\n\n\
         event: history\ndata: {{\"history\":{{\"history_id\":\"h1\"}}}}\n\n\
         event: reasoning_delta\ndata: {}\n\n\
         event: tool_call_delta\ndata: {{\"tool_call_id\":\"ts1\",\"tool_name\":\"ToolSearch\",\"arguments_delta\":\"{{\\\"tool_names\\\":[\\\"bash\\\"]}}\"}}\n\n\
         event: request_completion\ndata: {{\"status\":\"completed\",\"finish_reason\":\"tool_calls\"}}\n\n",
        json!({ "delta": repeated_long })
    );
    let r2 = format!(
        "event: reasoning_delta\ndata: {}\n\n\
         event: output_text_delta\ndata: {{\"delta\":\"done\"}}\n\n\
         event: request_completion\ndata: {{\"status\":\"completed\",\"finish_reason\":\"stop\"}}\n\n",
        json!({ "delta": repeated_long })
    );
    let mut runner2 = V5Runner::new(
        MockSink::default(),
        "deepseek-v4.1-flash",
        "umid-dedup-2",
        &declared,
        &offered,
        &ctx,
    )
    .unwrap();
    let mut opener = MockOpener {
        replies: VecDeque::from([MemReader::from_str(&r2)]),
        seen: Vec::new(),
    };
    runner2
        .run(MemReader::from_str(&r1), &mut opener, |_, _, _| None)
        .unwrap();
    let sink = runner2.into_sink();
    let reasonings: Vec<&str> = sink
        .events
        .iter()
        .filter_map(|e| e["choices"][0]["delta"]["reasoning_content"].as_str())
        .collect();
    assert_eq!(reasonings, vec![repeated_long, repeated_long]);
}

#[test]
fn resumes_with_initial_context_and_appends_new_history_ids() {
    let declared = HashSet::new();
    let ctx = dummy_ctx();
    let mut runner = V5Runner::new(
        MockSink::default(),
        "deepseek-v4.1-flash",
        "umid-resumed",
        &declared,
        &[],
        &ctx,
    )
    .unwrap()
    .with_session_state("ctx_prev".into(), vec!["h1".into(), "h2".into()]);

    // 续接响应不再下发 context_config，仅追加新 history_id h3。
    let body = concat!(
        "event: history\ndata: {\"history\":{\"history_id\":\"h2\"}}\n\n",
        "event: history\ndata: {\"history\":{\"history_id\":\"h3\"}}\n\n",
        "event: output_text_delta\ndata: {\"delta\":\"continued ok\"}\n\n",
        "event: request_completion\ndata: {\"status\":\"completed\",\"finish_reason\":\"stop\"}\n\n",
    );
    let mut opener = MockOpener {
        replies: VecDeque::new(),
        seen: Vec::new(),
    };
    runner
        .run(MemReader::from_str(body), &mut opener, |_, _, _| None)
        .unwrap();
    let snap = runner.session_snapshot();
    assert!(snap.clean_for_session);
    assert_eq!(snap.context_id, "ctx_prev");
    assert_eq!(snap.history_ids, vec!["h1", "h2", "h3"]);
    assert!(snap.can_continue_user);
}

#[test]
fn slow_history_frame_refreshes_stall_clock_while_progress_notice_still_stalls() {
    struct ClockSink {
        times: VecDeque<i64>,
        last: i64,
        events: Vec<Value>,
        seq: u64,
    }
    impl ClockSink {
        fn new(times: Vec<i64>) -> Self {
            let first = *times.first().unwrap_or(&0);
            Self {
                times: VecDeque::from(times),
                last: first,
                events: Vec::new(),
                seq: 0,
            }
        }
    }
    impl StreamSink for ClockSink {
        fn head(&mut self, _status: u16) -> Result<()> {
            Ok(())
        }
        fn event(&mut self, value: &Value) -> Result<()> {
            self.events.push(value.clone());
            Ok(())
        }
        fn bytes(&mut self, _data: &[u8]) -> Result<()> {
            Ok(())
        }
        fn now_ms(&mut self) -> Result<i64> {
            if let Some(t) = self.times.pop_front() {
                self.last = t;
            }
            Ok(self.last)
        }
        fn random_hex(&mut self, count: usize) -> Result<String> {
            self.seq += 1;
            let s = format!("{:0width$x}", self.seq, width = count * 2);
            Ok(s[s.len() - count * 2..].to_string())
        }
    }

    let declared = HashSet::new();
    let ctx = dummy_ctx();
    let t0 = 1_766_724_000_000_i64;
    let ok_sink = ClockSink::new(vec![t0, t0, t0 + 95_000, t0 + 96_000, t0 + 96_500]);
    let mut runner = V5Runner::new(
        ok_sink,
        "deepseek-v4.1-flash-1214-max",
        "u1",
        &declared,
        &[],
        &ctx,
    )
    .unwrap();
    let body_ok = concat!(
        "event: history\ndata: {\"history\":{\"history_id\":\"h1\",\"messages\":[{\"role\":\"user\",\"content\":\"long\"}]}}\n\n",
        "event: output_text_delta\ndata: {\"delta\":\"ok\"}\n\n",
        "event: request_completion\ndata: {\"status\":\"completed\",\"finish_reason\":\"stop\"}\n\n",
    );
    let mut opener = MockOpener {
        replies: VecDeque::new(),
        seen: Vec::new(),
    };
    runner
        .run(MemReader::from_str(body_ok), &mut opener, |_, _, _| None)
        .unwrap();

    let stall_sink = ClockSink::new(vec![t0, t0, t0 + 95_000, t0 + 190_000]);
    let mut runner2 = V5Runner::new(
        stall_sink,
        "deepseek-v4.1-flash-1214-max",
        "u2",
        &declared,
        &[],
        &ctx,
    )
    .unwrap();
    let body_stall = concat!(
        "event: history\ndata: {\"history\":{\"history_id\":\"h1\"}}\n\n",
        "event: progress_notice\ndata: {\"notice\":\"waiting\"}\n\n",
    );
    let err = runner2
        .run(MemReader::from_str(body_stall), &mut opener, |_, _, _| None)
        .expect_err("history 后持续 95s 仅 progress_notice 应触发 stall");
    assert_eq!(err.code.as_deref(), Some("trae_v5_stall"));
}
