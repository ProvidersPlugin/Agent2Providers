use super::*;

#[derive(Default)]
struct MockSink {
    head_status: Option<u16>,
    events: Vec<Value>,
    raw_bytes: Vec<String>,
    seq: u64,
}

impl StreamSink for MockSink {
    fn head(&mut self, status: u16) -> Result<()> {
        assert!(self.head_status.is_none(), "stream_head 不应重复发送");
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

#[test]
fn streams_reasoning_text_tool_calls_and_aggregates_multistep_usage() {
    let declared: HashSet<String> = ["read_file".to_string()].into_iter().collect();
    let offered = vec![OfferedTool {
        name: "read_file".into(),
        description: "Read".into(),
        parameters: json!({ "type": "object", "properties": { "path": { "type": "string" } }, "required": ["path"] }),
    }];
    let mut stream =
        V3Stream::new(MockSink::default(), "deepseek-v3.2", "task-sess-1", &declared, &offered)
            .unwrap();

    let sse = concat!(
        "event: task_created\ndata: {\"task_id\":\"t1\"}\n\n",
        "event: thought\ndata: {\"reasoning_content\":\"思考中\",\"thought\":\"先读文件\"}\n\n",
        "event: tool_call\ndata: {\"toolcall_id\":\"tc_1\",\"tool_name\":\"run_mcp\",\"arguments\":{\"server_name\":\"client\",\"tool_name\":\"client_read_file\",\"args\":\"{\\\"pa\"}}\n\n",
        "event: tool_call\ndata: {\"toolcall_id\":\"tc_1\",\"tool_name\":\"run_mcp\",\"arguments\":{\"args\":\"{\\\"path\\\":\\\"a.rs\\\"}\"}}\n\n",
        "event: token_usage\ndata: {\"prompt_tokens\":1000,\"completion_tokens\":20,\"cache_read_input_tokens\":800,\"reasoning_tokens\":10}\n\n",
        "event: token_usage\ndata: {\"prompt_tokens\":1000,\"completion_tokens\":20,\"cache_read_input_tokens\":800,\"reasoning_tokens\":10}\n\n",
        "event: token_usage\ndata: {\"prompt_tokens\":1050,\"completion_tokens\":35,\"reasoning_tokens\":5}\n\n",
        "event: turn_completion\ndata: {\"finish_reason\":\"tool_use\",\"task_completion\":true}\n\n",
    );

    stream.push(sse.as_bytes()).unwrap();
    stream.finish(|_, _, _| None).unwrap();
    assert!(stream.started);

    let sink = stream.into_sink();
    assert_eq!(sink.head_status, Some(200));
    assert_eq!(sink.events.len(), 3);
    assert_eq!(
        sink.events[0]["choices"][0]["delta"]["reasoning_content"],
        json!("思考中")
    );
    assert_eq!(
        sink.events[0]["choices"][0]["delta"]["content"],
        json!("先读文件")
    );
    assert!(sink.events[0].get("usage").is_none());

    let tc = &sink.events[1]["choices"][0]["delta"]["tool_calls"][0];
    assert_eq!(tc["id"], json!("tc_1"));
    assert_eq!(tc["function"]["name"], json!("read_file"));
    assert_eq!(tc["function"]["arguments"], json!("{\"path\":\"a.rs\"}"));

    assert_eq!(
        sink.events[2]["choices"][0]["finish_reason"],
        json!("tool_calls")
    );
    assert_eq!(sink.events[2]["usage"]["prompt_tokens"], json!(1000));
    assert_eq!(sink.events[2]["usage"]["completion_tokens"], json!(55));
    assert_eq!(sink.events[2]["usage"]["total_tokens"], json!(1055));
    assert_eq!(
        sink.events[2]["usage"]["completion_tokens_details"]["reasoning_tokens"],
        json!(15)
    );
    assert_eq!(
        sink.events[2]["usage"]["prompt_tokens_details"]["cached_tokens"],
        json!(800)
    );
    assert_eq!(
        sink.raw_bytes.last().map(String::as_str),
        Some("data: [DONE]\n\n")
    );
}

#[test]
fn pre_stream_error_never_sends_head_and_allows_fallback() {
    let declared = HashSet::new();
    let mut stream =
        V3Stream::new(MockSink::default(), "deepseek-v3.2", "s1", &declared, &[]).unwrap();
    let sse = "event: error\ndata: {\"code\":4001,\"message\":\"config item is empty\"}\n\n";
    stream.push(sse.as_bytes()).unwrap();
    assert!(stream.should_stop_early());
    let err = stream.finish(|_, _, _| None).expect_err("应返回错误");
    assert_eq!(err.upstream_code, Some(4001));
    assert!(!stream.started);
    let sink = stream.into_sink();
    assert_eq!(sink.head_status, None);
    assert!(sink.events.is_empty());
}

#[test]
fn rejects_stream_missing_turn_completion_or_empty_output() {
    let declared = HashSet::new();
    let mut incomplete =
        V3Stream::new(MockSink::default(), "m", "s1", &declared, &[]).unwrap();
    incomplete
        .push(b"event: thought\ndata: {\"thought\":\"partial\"}\n\n")
        .unwrap();
    let err = incomplete.finish(|_, _, _| None).expect_err("未完成流必须报错");
    assert_eq!(err.code.as_deref(), Some("trae_missing_terminal"));
    assert!(incomplete.started);

    let mut empty = V3Stream::new(MockSink::default(), "m", "s2", &declared, &[]).unwrap();
    empty
        .push(b"event: turn_completion\ndata: {\"task_completion\":false}\n\n")
        .unwrap();
    let err = empty.finish(|_, _, _| None).expect_err("空输出必须报错");
    assert_eq!(err.status, Some(502));
    assert!(!empty.started);
}

#[test]
fn recovers_dsml_tool_calls_from_v3_text_stream() {
    let declared: HashSet<String> = ["read_file".to_string()].into_iter().collect();
    let offered = vec![OfferedTool {
        name: "read_file".into(),
        description: "Read".into(),
        parameters: json!({ "type": "object", "properties": { "path": { "type": "string" } }, "required": ["path"] }),
    }];
    let mut stream = V3Stream::new(
        MockSink::default(),
        "deepseek-v4.1-flash-1214",
        "s3",
        &declared,
        &offered,
    )
    .unwrap();
    let dsml = "<｜｜DSML｜｜ calls><｜｜DSML｜｜ invoke name=\"run_mcp\"><｜｜DSML｜｜ parameter name=\"tool_name\" string=\"true\">client_read_file</｜｜DSML｜｜ parameter><｜｜DSML｜｜ parameter name=\"args\" string=\"false\">{\"path\":\"Cargo.toml\"}</｜｜DSML｜｜ parameter></｜｜DSML｜｜ invoke></｜｜DSML｜｜ calls>";
    let sse = format!(
        "event: thought\ndata: {}\n\nevent: turn_completion\ndata: {{\"finish_reason\":\"stop\",\"task_completion\":true}}\n\n",
        json!({ "thought": dsml })
    );
    stream.push(sse.as_bytes()).unwrap();
    stream.finish(|_, _, _| None).unwrap();
    let sink = stream.into_sink();
    let leaked: String = sink
        .events
        .iter()
        .filter_map(|e| e["choices"][0]["delta"]["content"].as_str())
        .collect();
    assert_eq!(leaked, "");
    let tc = sink
        .events
        .iter()
        .find_map(|e| e["choices"][0]["delta"]["tool_calls"].as_array())
        .expect("应还原为 tool_calls");
    assert_eq!(tc[0]["function"]["name"], json!("read_file"));
    assert_eq!(
        serde_json::from_str::<Value>(tc[0]["function"]["arguments"].as_str().unwrap()).unwrap(),
        json!({ "path": "Cargo.toml" })
    );
    assert_eq!(
        sink.events.last().unwrap()["choices"][0]["finish_reason"],
        json!("tool_calls")
    );
}

#[test]
fn filters_v3_placeholder_slots_and_fixes_finish_reason_on_placeholder_only_turn() {
    let declared: HashSet<String> = ["read_file".to_string()].into_iter().collect();
    let offered = vec![OfferedTool {
        name: "read_file".into(),
        description: "Read".into(),
        parameters: json!({ "type": "object", "properties": { "path": { "type": "string" } }, "required": ["path"] }),
    }];

    // 1. 纯占位槽回合（含 client_ 前缀与 run_mcp 内层）：静默过滤并将 finish_reason 修正为 stop。
    let mut stream =
        V3Stream::new(MockSink::default(), "deepseek-v3.2", "s_ph1", &declared, &offered).unwrap();
    let sse = concat!(
        "event: output\ndata: {\"content\":\"已回答完毕\"}\n\n",
        "event: tool_call\ndata: {\"toolcall_id\":\"ph_1\",\"tool_name\":\"client___trae_client_tool_slot_0\",\"arguments\":{}}\n\n",
        "event: tool_call\ndata: {\"toolcall_id\":\"ph_2\",\"tool_name\":\"run_mcp\",\"arguments\":{\"server_name\":\"client\",\"tool_name\":\"__trae_client_tool_slot_3\",\"args\":\"{}\"}}\n\n",
        "event: turn_completion\ndata: {\"finish_reason\":\"tool_use\",\"task_completion\":true}\n\n",
    );
    stream.push(sse.as_bytes()).unwrap();
    stream.finish(|_, _, _| None).unwrap();
    let sink = stream.into_sink();
    assert!(!sink
        .events
        .iter()
        .any(|e| e["choices"][0]["delta"].get("tool_calls").is_some()));
    assert_eq!(
        sink.events.last().unwrap()["choices"][0]["finish_reason"],
        json!("stop")
    );

    // 2. 混合回合：丢弃占位槽，同时把 client_read_file 剥离前缀后正常透传给客户端。
    let mut stream2 =
        V3Stream::new(MockSink::default(), "deepseek-v3.2", "s_ph2", &declared, &offered).unwrap();
    let sse2 = concat!(
        "event: tool_call\ndata: {\"toolcall_id\":\"ph_1\",\"tool_name\":\"client___trae_client_tool_slot_1\",\"arguments\":{}}\n\n",
        "event: tool_call\ndata: {\"toolcall_id\":\"tc_real\",\"tool_name\":\"client_read_file\",\"arguments\":{\"path\":\"lib.rs\"}}\n\n",
        "event: turn_completion\ndata: {\"finish_reason\":\"tool_use\",\"task_completion\":true}\n\n",
    );
    stream2.push(sse2.as_bytes()).unwrap();
    stream2.finish(|_, _, _| None).unwrap();
    let sink2 = stream2.into_sink();
    let tc = sink2
        .events
        .iter()
        .find_map(|e| e["choices"][0]["delta"]["tool_calls"].as_array())
        .expect("真实工具调用应保留");
    assert_eq!(tc.len(), 1);
    assert_eq!(tc[0]["function"]["name"], json!("read_file"));

    // 3. 客户端显式声明同名占位槽工具时避让不误杀。
    let custom_declared: HashSet<String> = ["__trae_client_tool_slot_0".to_string()]
        .into_iter()
        .collect();
    let custom_offered = vec![OfferedTool {
        name: "__trae_client_tool_slot_0".into(),
        description: "custom".into(),
        parameters: json!({ "type": "object", "properties": {} }),
    }];
    let mut stream3 = V3Stream::new(
        MockSink::default(),
        "deepseek-v3.2",
        "s_ph3",
        &custom_declared,
        &custom_offered,
    )
    .unwrap();
    let sse3 = concat!(
        "event: tool_call\ndata: {\"toolcall_id\":\"tc_c\",\"tool_name\":\"client___trae_client_tool_slot_0\",\"arguments\":{}}\n\n",
        "event: turn_completion\ndata: {\"finish_reason\":\"tool_use\",\"task_completion\":true}\n\n",
    );
    stream3.push(sse3.as_bytes()).unwrap();
    stream3.finish(|_, _, _| None).unwrap();
    let sink3 = stream3.into_sink();
    let tc3 = sink3
        .events
        .iter()
        .find_map(|e| e["choices"][0]["delta"]["tool_calls"].as_array())
        .expect("客户端显式声明的同名工具应放行");
    assert_eq!(tc3[0]["function"]["name"], json!("__trae_client_tool_slot_0"));
}
